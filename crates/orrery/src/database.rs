//! orrery's store, on redb, and the `server.database.*` endpoints, after Moonraker's
//! `database.py`.
//!
//! Namespaces hold top-level keys with JSON values. A dotted key (`a.b.c`) or a list key reaches
//! into a value's objects. The `moonraker` namespace can be read but not written by clients, and
//! the `database` namespace can't be reached at all.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use redb::{ReadableDatabase, ReadableTable, TableDefinition};
use serde_json::{Map, Value, json};

use crate::api::{ApiError, ApiResult, Request, RequestType, Transports, handler, python_type};
use crate::config::Config;
use crate::klippy::KlippyState;
use crate::server::{App, Paths};

/// `(namespace, key) -> JSON`.
pub(crate) const NAMESPACES: TableDefinition<(&str, &str), &[u8]> = TableDefinition::new("namespaces");
/// orrery's own data, like gcode metadata, which the API doesn't reach. `(namespace, key) -> JSON`.
pub(crate) const LOCAL: TableDefinition<(&str, &str), &[u8]> = TableDefinition::new("local");
/// Moonraker's `job_history` table: `(instance_id, job_id) -> JSON` of the other columns.
pub(crate) const JOB_HISTORY: TableDefinition<(&str, u64), &[u8]> = TableDefinition::new("job_history");
/// Moonraker's `job_totals` table: `(provider, field, instance_id) -> JSON [maximum, total]`.
pub(crate) const JOB_TOTALS: TableDefinition<(&str, &str, &str), &[u8]> = TableDefinition::new("job_totals");

/// The `instance_id` orrery writes. Rows imported from other printers keep their own.
pub const INSTANCE: &str = "default";

/// One `job_totals` row: provider, field, maximum, total.
pub type TotalsRow = (String, String, Value, Value);

pub struct Database {
    db: redb::Database,
    path: PathBuf,
    /// Namespaces with at least one key, plus the registered ones.
    namespaces: Mutex<BTreeSet<String>>,
    protected: BTreeSet<String>,
    forbidden: BTreeSet<String>,
    /// Held while a write or a backup runs, so a backup copies a consistent file.
    write_lock: Mutex<()>,
    /// The time of each commit, for `/metrics`.
    pub commit_time: crate::metrics::Histogram,
    backup_interval: Duration,
    backup_count: usize,
}

const DEFAULT_BACKUP_INTERVAL: Duration = Duration::from_secs(7 * 86_400);
const DEFAULT_BACKUP_COUNT: i64 = 3;
const AUTO_BACKUP_PREFIX: &str = "orrery-auto-";
const AUTO_BACKUP_SUFFIX: &str = ".redb";
const STARTUP_BACKUP_GRACE: Duration = Duration::from_secs(60);
const BACKUP_CHECK_INTERVAL: Duration = Duration::from_secs(3600);

/// redb's page cache, in bytes. Half of it may also hold a write transaction's pages.
const CACHE_SIZE: usize = 1024 * 1024;

/// Where the store is: `orrery.redb` in `--database`, `[database] database_path`, or the data
/// folder's `database`.
pub fn file(config: &Config, paths: &Paths) -> std::path::PathBuf {
    let dir = match paths.database.as_ref() {
        Some(p) => p.clone(),
        None => match config.section("database").get_opt_str("database_path") {
            Some(p) => Path::new(&p).to_path_buf(),
            None => paths.database_dir(),
        },
    };
    dir.join("orrery.redb")
}

/// What `orrery preflight` finds of the store.
#[derive(Debug, PartialEq)]
pub enum Readable {
    /// This version reads it.
    Yes,
    /// There's none yet; orrery makes one when it starts.
    Missing,
    /// Another process, the running orrery, has it open.
    InUse,
}

/// Opens the store read-only, without changing it, to check that this version reads it.
pub fn check_readable(path: &Path) -> Result<Readable> {
    if !path.exists() {
        return Ok(Readable::Missing);
    }
    let db = match redb::Builder::new().set_cache_size(CACHE_SIZE).open_read_only(path) {
        Ok(db) => db,
        Err(redb::DatabaseError::DatabaseAlreadyOpen) => return Ok(Readable::InUse),
        Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
    };
    let tx = db.begin_read()?;
    // A table that isn't there yet is one orrery makes when it starts.
    let tables = [
        tx.open_table(NAMESPACES).map(drop),
        tx.open_table(LOCAL).map(drop),
        tx.open_table(JOB_HISTORY).map(drop),
        tx.open_table(JOB_TOTALS).map(drop),
    ];
    for table in tables {
        match table {
            Ok(()) | Err(redb::TableError::TableDoesNotExist(_)) => {}
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }
    Ok(Readable::Yes)
}

/// Where a staged restore lives while waiting for a restart to swap it into place.
pub fn restore_staging_path(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".restore");
    PathBuf::from(os)
}

/// Atomically moves `orrery.redb.restore` over `orrery.redb` if a restore was staged.
pub fn apply_pending_restore(db_path: &Path) -> Result<()> {
    let staged = restore_staging_path(db_path);
    if staged.is_file() {
        tracing::info!("Applying pending database restore from {}", staged.display());
        std::fs::rename(&staged, db_path)
            .with_context(|| format!("applying pending restore from {} to {}", staged.display(), db_path.display()))?;
    }
    Ok(())
}

impl Database {
    pub fn open(config: &Config, paths: &Paths) -> Result<Self> {
        let section = config.section("database");
        section.get_bool("enable_database_debug", false)?;
        let backup_interval = if section.has("backup_interval") {
            section.get_duration("backup_interval", DEFAULT_BACKUP_INTERVAL)?
        } else {
            DEFAULT_BACKUP_INTERVAL
        };
        let backup_count_raw = if section.has("backup_count") {
            section.get_int("backup_count", DEFAULT_BACKUP_COUNT)?
        } else {
            DEFAULT_BACKUP_COUNT
        };
        let backup_count = usize::try_from(backup_count_raw).map_err(|_| {
            anyhow::anyhow!("[database] backup_count: expected a non-negative integer, got {backup_count_raw}")
        })?;
        let path = file(config, paths);
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        apply_pending_restore(&path)?;
        // redb's default cache is 1 GiB, so it grows to hold every page orrery reads: 3.7 MB on
        // bluev2 (2026-11-22), and more as the history grows. The kernel caches the file anyway.
        let db = redb::Builder::new()
            .set_cache_size(CACHE_SIZE)
            .create(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        // It holds the API keys, so only orrery's own user may read it. Backups copy the mode.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("making {} readable by orrery's user only", path.display()))?;
        // Check tables in a read transaction first so startups don't bump `orrery.redb`'s mtime
        // unnecessarily (which would defeat periodic backup skip-if-unchanged).
        let missing_tables = {
            let tx = db.begin_read()?;
            let checks = [
                tx.open_table(NAMESPACES).map(drop),
                tx.open_table(LOCAL).map(drop),
                tx.open_table(JOB_HISTORY).map(drop),
                tx.open_table(JOB_TOTALS).map(drop),
            ];
            let mut missing = false;
            for check in checks {
                match check {
                    Ok(()) => {}
                    Err(redb::TableError::TableDoesNotExist(_)) => missing = true,
                    Err(e) => return Err(e.into()),
                }
            }
            missing
        };
        if missing_tables {
            let tx = db.begin_write()?;
            tx.open_table(NAMESPACES)?;
            tx.open_table(LOCAL)?;
            tx.open_table(JOB_HISTORY)?;
            tx.open_table(JOB_TOTALS)?;
            tx.commit()?;
        }
        let mut namespaces: BTreeSet<String> = ["moonraker".to_owned(), "database".to_owned()].into();
        {
            let tx = db.begin_read()?;
            let table = tx.open_table(NAMESPACES)?;
            for entry in table.iter()? {
                let (k, _) = entry?;
                namespaces.insert(k.value().0.to_owned());
            }
        }
        let this = Self {
            db,
            path,
            namespaces: Mutex::new(namespaces),
            protected: ["moonraker".to_owned()].into(),
            forbidden: ["database".to_owned()].into(),
            write_lock: Mutex::new(()),
            commit_time: crate::metrics::Histogram::new(),
            backup_interval,
            backup_count,
        };
        if this.get_record("moonraker", "instance_id")?.is_none() {
            this.put_record("moonraker", "instance_id", &json!("default"))?;
        }
        Ok(this)
    }

    /// Commits a write, and records how long it took.
    pub(crate) fn commit(&self, tx: redb::WriteTransaction) -> Result<()> {
        let started = std::time::Instant::now();
        tx.commit()?;
        self.commit_time.observe(started.elapsed());
        Ok(())
    }

    /// The store's file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The redb database, for the import, which writes several tables in one transaction.
    pub(crate) fn raw(&self) -> &redb::Database {
        &self.db
    }

    fn get_record(&self, namespace: &str, key: &str) -> Result<Option<Value>> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(NAMESPACES)?;
        Ok(match table.get((namespace, key))? {
            Some(v) => Some(serde_json::from_slice(v.value())?),
            None => None,
        })
    }

    fn put_record(&self, namespace: &str, key: &str, value: &Value) -> Result<()> {
        let tx = self.db.begin_write()?;
        tx.open_table(NAMESPACES)?.insert((namespace, key), serde_json::to_vec(value)?.as_slice())?;
        self.commit(tx)?;
        self.namespaces.lock().expect("namespaces lock").insert(namespace.to_owned());
        Ok(())
    }

    fn delete_record(&self, namespace: &str, key: &str) -> Result<()> {
        let tx = self.db.begin_write()?;
        tx.open_table(NAMESPACES)?.remove((namespace, key))?;
        self.commit(tx)?;
        Ok(())
    }

    fn namespace_items(&self, namespace: &str) -> Result<Map<String, Value>> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(NAMESPACES)?;
        let mut out = Map::new();
        for entry in table.range((namespace, "")..)? {
            let (k, v) = entry?;
            let (ns, key) = k.value();
            if ns != namespace {
                break;
            }
            out.insert(key.to_owned(), serde_json::from_slice(v.value())?);
        }
        Ok(out)
    }

    /// Forgets a namespace whose last key was deleted, unless it's registered.
    fn drop_if_empty(&self, namespace: &str) -> Result<()> {
        if namespace != "moonraker" && namespace != "database" && self.namespace_items(namespace)?.is_empty() {
            self.namespaces.lock().expect("namespaces lock").remove(namespace);
        }
        Ok(())
    }

    pub fn namespaces(&self) -> Vec<String> {
        self.namespaces.lock().expect("namespaces lock").iter().cloned().collect()
    }

    /// Reads a key, or the whole namespace when `key` is `None`.
    pub fn get_item(&self, namespace: &str, key: Option<&[String]>) -> ApiResult {
        let Some(keys) = key else {
            if !self.namespaces.lock().expect("namespaces lock").contains(namespace) {
                return Err(ApiError::not_found(format!("Namespace '{namespace}' not found")));
            }
            return Ok(Value::Object(self.namespace_items(namespace)?));
        };
        let not_found =
            || ApiError::not_found(format!("Key '{}' in namespace '{namespace}' not found", keys.join(".")));
        let record = self.get_record(namespace, &keys[0])?.ok_or_else(not_found)?;
        keys[1..].iter().try_fold(record, |v, k| v.get(k).cloned().ok_or_else(not_found))
    }

    pub fn insert_item(&self, namespace: &str, keys: &[String], value: Value) -> Result<(), ApiError> {
        // Moonraker silently skips storing a null.
        if value.is_null() {
            return Ok(());
        }
        let _guard = self.write_lock.lock().expect("write lock");
        let record = if keys.len() == 1 {
            value
        } else {
            let mut record = match self.get_record(namespace, &keys[0])? {
                Some(v @ Value::Object(_)) => v,
                // A plain value below which a key is written is replaced by an object.
                _ => json!({}),
            };
            let mut item = &mut record;
            for k in &keys[1..keys.len() - 1] {
                let obj = item.as_object_mut().expect("checked below");
                item = obj.entry(k.clone()).or_insert_with(|| json!({}));
                if !item.is_object() {
                    return Err(ApiError::bad_request(format!(
                        "Item at key '{}' in namespace '{namespace}'is not a dictionary object, cannot insert",
                        keys[..keys.len() - 1].join(".")
                    )));
                }
            }
            item.as_object_mut().expect("checked above").insert(keys[keys.len() - 1].clone(), value);
            record
        };
        self.put_record(namespace, &keys[0], &record)?;
        Ok(())
    }

    pub fn delete_item(&self, namespace: &str, keys: &[String]) -> ApiResult {
        let _guard = self.write_lock.lock().expect("write lock");
        let not_found =
            || ApiError::not_found(format!("Key '{}' in namespace '{namespace}' not found", keys.join(".")));
        let mut record = self.get_record(namespace, &keys[0])?.ok_or_else(not_found)?;
        if keys.len() == 1 {
            self.delete_record(namespace, &keys[0])?;
            self.drop_if_empty(namespace)?;
            return Ok(record);
        }
        let mut item = &mut record;
        for k in &keys[1..keys.len() - 1] {
            item = item.get_mut(k).ok_or_else(not_found)?;
        }
        let removed = item.as_object_mut().and_then(|o| o.remove(&keys[keys.len() - 1])).ok_or_else(not_found)?;
        if record.as_object().is_some_and(Map::is_empty) {
            self.delete_record(namespace, &keys[0])?;
            self.drop_if_empty(namespace)?;
        } else {
            self.put_record(namespace, &keys[0], &record)?;
        }
        Ok(removed)
    }

    /// Every key in one of orrery's own namespaces.
    pub fn local_items(&self, namespace: &str) -> Result<Vec<(String, Value)>> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(LOCAL)?;
        let mut out = Vec::new();
        for entry in table.range((namespace, "")..)? {
            let (k, v) = entry?;
            let (ns, key) = k.value();
            if ns != namespace {
                break;
            }
            out.push((key.to_owned(), serde_json::from_slice(v.value())?));
        }
        Ok(out)
    }

    /// A namespace's items as their stored JSON text, without parsing them.
    pub fn local_items_text(&self, namespace: &str) -> Result<Vec<(String, Box<str>)>> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(LOCAL)?;
        let mut out = Vec::new();
        for entry in table.range((namespace, "")..)? {
            let (k, v) = entry?;
            let (ns, key) = k.value();
            if ns != namespace {
                break;
            }
            let text = std::str::from_utf8(v.value()).with_context(|| format!("{namespace} {key} isn't UTF-8"))?;
            out.push((key.to_owned(), text.into()));
        }
        Ok(out)
    }

    pub fn local_put(&self, namespace: &str, key: &str, value: &Value) -> Result<()> {
        self.local_put_text(namespace, key, &serde_json::to_string(value)?)
    }

    /// Stores an item that's already JSON text.
    pub fn local_put_text(&self, namespace: &str, key: &str, json: &str) -> Result<()> {
        let _guard = self.write_lock.lock().expect("write lock");
        let tx = self.db.begin_write()?;
        tx.open_table(LOCAL)?.insert((namespace, key), json.as_bytes())?;
        self.commit(tx)?;
        Ok(())
    }

    pub fn local_delete(&self, namespace: &str, keys: &[String]) -> Result<()> {
        let _guard = self.write_lock.lock().expect("write lock");
        let tx = self.db.begin_write()?;
        {
            let mut table = tx.open_table(LOCAL)?;
            for k in keys {
                table.remove((namespace, k.as_str()))?;
            }
        }
        self.commit(tx)?;
        Ok(())
    }

    // *** Job history ***

    /// The id the next job gets: one past the highest, as SQLite's rowid does.
    pub fn history_next_id(&self) -> Result<u64> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(JOB_HISTORY)?;
        let last = table.range((INSTANCE, 0)..=(INSTANCE, u64::MAX))?.next_back().transpose()?;
        Ok(last.map_or(1, |(k, _)| k.value().1 + 1))
    }

    pub fn history_put(&self, job_id: u64, row: &Value) -> Result<()> {
        let _guard = self.write_lock.lock().expect("write lock");
        let tx = self.db.begin_write()?;
        tx.open_table(JOB_HISTORY)?.insert((INSTANCE, job_id), serde_json::to_vec(row)?.as_slice())?;
        self.commit(tx)?;
        Ok(())
    }

    pub fn history_get(&self, job_id: u64) -> Result<Option<Value>> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(JOB_HISTORY)?;
        Ok(match table.get((INSTANCE, job_id))? {
            Some(v) => Some(serde_json::from_slice(v.value())?),
            None => None,
        })
    }

    /// Calls `visit` for each job in id order until it returns false.
    pub fn history_scan(&self, descending: bool, mut visit: impl FnMut(u64, Value) -> bool) -> Result<()> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(JOB_HISTORY)?;
        let range = table.range((INSTANCE, 0)..=(INSTANCE, u64::MAX))?;
        let iter: Box<dyn Iterator<Item = _>> = if descending { Box::new(range.rev()) } else { Box::new(range) };
        for entry in iter {
            let (k, v) = entry?;
            if !visit(k.value().1, serde_json::from_slice(v.value())?) {
                break;
            }
        }
        Ok(())
    }

    /// Removes one job. Returns false if there was none.
    pub fn history_delete(&self, job_id: u64) -> Result<bool> {
        let _guard = self.write_lock.lock().expect("write lock");
        let tx = self.db.begin_write()?;
        let removed = tx.open_table(JOB_HISTORY)?.remove((INSTANCE, job_id))?.is_some();
        self.commit(tx)?;
        Ok(removed)
    }

    /// Removes every job and returns their ids.
    pub fn history_delete_all(&self) -> Result<Vec<u64>> {
        let _guard = self.write_lock.lock().expect("write lock");
        let tx = self.db.begin_write()?;
        let mut ids = Vec::new();
        {
            let mut table = tx.open_table(JOB_HISTORY)?;
            for entry in table.extract_from_if((INSTANCE, 0)..=(INSTANCE, u64::MAX), |_, _| true)? {
                ids.push(entry?.0.value().1);
            }
        }
        self.commit(tx)?;
        Ok(ids)
    }

    /// Changes the status of every job that has `from`. Returns their ids.
    pub fn history_replace_status(&self, from: &str, to: &str) -> Result<Vec<u64>> {
        let _guard = self.write_lock.lock().expect("write lock");
        let mut changed = Vec::new();
        self.history_scan(false, |id, row| {
            if row.get("status").and_then(Value::as_str) == Some(from) {
                changed.push((id, row));
            }
            true
        })?;
        let tx = self.db.begin_write()?;
        {
            let mut table = tx.open_table(JOB_HISTORY)?;
            for (id, row) in &mut changed {
                row["status"] = json!(to);
                table.insert((INSTANCE, *id), serde_json::to_vec(row)?.as_slice())?;
            }
        }
        self.commit(tx)?;
        Ok(changed.into_iter().map(|(id, _)| id).collect())
    }

    pub fn totals_load(&self) -> Result<Vec<TotalsRow>> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(JOB_TOTALS)?;
        let mut out = Vec::new();
        for entry in table.iter()? {
            let (k, v) = entry?;
            let (provider, field, instance) = k.value();
            if instance != INSTANCE {
                continue;
            }
            let (maximum, total): (Value, Value) = serde_json::from_slice(v.value())?;
            out.push((provider.to_owned(), field.to_owned(), maximum, total));
        }
        Ok(out)
    }

    /// Replaces this instance's totals.
    pub fn totals_save(&self, rows: &[TotalsRow]) -> Result<()> {
        let _guard = self.write_lock.lock().expect("write lock");
        let tx = self.db.begin_write()?;
        {
            let mut table = tx.open_table(JOB_TOTALS)?;
            table.retain(|(_, _, instance), _| instance != INSTANCE)?;
            for (provider, field, maximum, total) in rows {
                table.insert(
                    (provider.as_str(), field.as_str(), INSTANCE),
                    serde_json::to_vec(&(maximum, total))?.as_slice(),
                )?;
            }
        }
        self.commit(tx)?;
        Ok(())
    }

    /// Copies the store atomically to `dest` with `0o600` permissions. Writes wait until done.
    pub fn backup_sync(&self, dest: &Path) -> Result<()> {
        let _guard = self.write_lock.lock().expect("write lock");
        atomic_copy_file(&self.path, dest).with_context(|| format!("copying the store to {}", dest.display()))
    }
}

fn unique_tmp_path(parent: &Path, file_name: &str) -> PathBuf {
    static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".tmp-{file_name}-{}-{seq}", std::process::id()))
}

/// Copies `src` to `dest` via a hidden temp file in `dest.parent()`, sets `0o600` permissions,
/// calls `sync_all()`, and atomically renames it into place.
fn atomic_copy_file(src: &Path, dest: &Path) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let file_name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = unique_tmp_path(parent, file_name);

    let res = (|| -> Result<()> {
        let mut src_file = std::fs::File::open(src).with_context(|| format!("opening {}", src.display()))?;
        let mut dst_file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting permissions on {}", tmp.display()))?;
        std::io::copy(&mut src_file, &mut dst_file)
            .with_context(|| format!("copying {} to {}", src.display(), tmp.display()))?;
        dst_file.sync_all().with_context(|| format!("syncing {}", tmp.display()))?;
        drop(dst_file);
        std::fs::rename(&tmp, dest).with_context(|| format!("renaming {} to {}", tmp.display(), dest.display()))?;
        Ok(())
    })();

    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Splits a key the way Moonraker's `parse_namespace_key` does.
fn parse_key(key: &Value) -> Result<Vec<String>, ApiError> {
    let parts: Vec<String> = match key {
        Value::String(s) => s.split('.').map(str::to_owned).collect(),
        Value::Array(items) => items.iter().map(|i| i.as_str().unwrap_or_default().to_owned()).collect(),
        _ => Vec::new(),
    };
    if parts.is_empty() || parts.iter().any(String::is_empty) {
        let shown = match key {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        return Err(ApiError::bad_request(format!("Invalid Key Format: '{shown}'")));
    }
    Ok(parts)
}

pub fn register_endpoints(app: &Arc<App>) {
    let mut r = app.registry.write().expect("registry lock");
    r.register(
        "/server/database/item",
        &[RequestType::Get, RequestType::Post, RequestType::Delete],
        Transports::All,
        handler(item_request),
    );
    r.register("/server/database/list", &[RequestType::Get], Transports::All, handler(list_request));
    r.register(
        "/server/database/backup",
        &[RequestType::Post, RequestType::Delete],
        Transports::All,
        handler(backup_request),
    );
    r.register("/server/database/restore", &[RequestType::Post], Transports::All, handler(restore_request));
}

async fn item_request(app: Arc<App>, req: Request) -> ApiResult {
    let namespace = req.args.str("namespace")?;
    if app.database.forbidden.contains(&namespace) {
        return Err(ApiError::new(403, format!("Read/Write access to namespace '{namespace}' is forbidden")));
    }
    let key = req.args.get("key").cloned().unwrap_or(Value::Null);
    let value = match req.kind {
        RequestType::Get => {
            let keys = match &key {
                Value::Null => None,
                Value::String(_) | Value::Array(_) => Some(parse_key(&key)?),
                other => {
                    return Err(ApiError::bad_request(format!(
                        "Value for argument 'key' is an invalid type: {}",
                        python_type(other)
                    )));
                }
            };
            let app = app.clone();
            let ns = namespace.clone();
            tokio::task::spawn_blocking(move || app.database.get_item(&ns, keys.as_deref()))
                .await
                .map_err(|e| ApiError::new(500, e.to_string()))??
        }
        kind => {
            if app.database.protected.contains(&namespace) {
                return Err(ApiError::new(403, format!("Write access to namespace '{namespace}' is forbidden")));
            }
            let key = req.args.require("key")?.clone();
            if !matches!(key, Value::String(_) | Value::Array(_)) {
                return Err(ApiError::bad_request(format!(
                    "Value for argument 'key' is an invalid type: {}",
                    python_type(&key)
                )));
            }
            let keys = parse_key(&key)?;
            let post_value = if kind == RequestType::Post { Some(req.args.require("value")?.clone()) } else { None };
            let app = app.clone();
            let ns = namespace.clone();
            tokio::task::spawn_blocking(move || {
                if let Some(value) = post_value {
                    app.database.insert_item(&ns, &keys, value.clone())?;
                    Ok(value)
                } else {
                    app.database.delete_item(&ns, &keys)
                }
            })
            .await
            .map_err(|e| ApiError::new(500, e.to_string()))??
        }
    };
    Ok(json!({"namespace": namespace, "key": key, "value": value}))
}

async fn list_request(app: Arc<App>, _req: Request) -> ApiResult {
    tokio::task::spawn_blocking(move || {
        let db = &app.database;
        let namespaces: Vec<String> = db.namespaces().into_iter().filter(|n| !db.forbidden.contains(n)).collect();
        let dir = app.paths.backup_dir();
        let mut backups: Vec<String> = std::fs::read_dir(&dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|name| !name.starts_with('.'))
                    .collect()
            })
            .unwrap_or_default();
        backups.sort();
        Ok(json!({"namespaces": namespaces, "backups": backups}))
    })
    .await
    .map_err(|e| ApiError::new(500, e.to_string()))?
}

async fn backup_request(app: Arc<App>, req: Request) -> ApiResult {
    let dir = app.paths.backup_dir();
    let name = match req.kind {
        RequestType::Post => match req.args.opt_str("filename")? {
            Some(n) => n,
            None => format!("orrery-backup-{}.redb", timestamp()),
        },
        _ => req.args.str("filename")?,
    };
    let path = dir.join(&name);
    let inside = Path::new(&name).components().all(|c| matches!(c, std::path::Component::Normal(_)));
    if !inside || name.is_empty() {
        return Err(ApiError::bad_request(format!("Invalid name {name}.")));
    }
    let is_post = req.kind == RequestType::Post;
    let path_for_task = path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
        if is_post {
            app.database.backup_sync(&path_for_task)?;
        } else {
            if !path_for_task.is_file() {
                return Err(ApiError::not_found(format!("Backup file {name} does not exist")));
            }
            std::fs::remove_file(&path_for_task).map_err(|e| ApiError::new(500, e.to_string()))?;
        }
        Ok(())
    })
    .await
    .map_err(|e| ApiError::new(500, e.to_string()))??;
    Ok(json!({"backup_path": path.to_string_lossy()}))
}

fn is_printing(app: &App) -> bool {
    let stats = app.job_state.last_stats();
    let state = stats.get("state").and_then(Value::as_str).unwrap_or_default();
    app.klippy.state().0 == KlippyState::Ready && matches!(state, "printing" | "paused")
}

async fn restore_request(app: Arc<App>, req: Request) -> ApiResult {
    let name = req.args.str("filename")?;
    let inside = Path::new(&name).components().all(|c| matches!(c, std::path::Component::Normal(_)));
    if !inside || name.is_empty() {
        return Err(ApiError::bad_request(format!("Invalid name {name}.")));
    }
    if is_printing(&app) {
        return Err(ApiError::bad_request("Cannot restore database while printing"));
    }
    let backup_path = app.paths.backup_dir().join(&name);
    let backup_for_task = backup_path.clone();
    let db_path = app.database.path().to_path_buf();
    let name_for_err = name.clone();
    tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
        if !backup_for_task.is_file() {
            return Err(ApiError::not_found(format!("Backup file {name_for_err} does not exist")));
        }
        let staging = restore_staging_path(&db_path);
        stage_validated_backup(&backup_for_task, &staging, &name_for_err)?;
        Ok(())
    })
    .await
    .map_err(|e| ApiError::new(500, e.to_string()))??;

    let restart_app = app.clone();
    tokio::spawn(async move {
        // Time for the answer to reach the client before the connections close.
        tokio::time::sleep(Duration::from_millis(100)).await;
        restart_app.restart.notify_one();
    });
    Ok(json!({"backup_path": backup_path.to_string_lossy()}))
}

/// Copies `backup_path` to a hidden `0o600` temp file next to `staging_path`, validates it as a
/// readable `redb` store (recovering a dirty header from a live copy if needed), syncs, and
/// atomically renames it to `staging_path`.
fn stage_validated_backup(backup_path: &Path, staging_path: &Path, name: &str) -> Result<(), ApiError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let parent = staging_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| ApiError::new(500, e.to_string()))?;
    let file_name = staging_path.file_name().and_then(|n| n.to_str()).unwrap_or("restore");
    let tmp = unique_tmp_path(parent, file_name);

    let res = (|| -> Result<(), ApiError> {
        {
            let mut src_file = std::fs::File::open(backup_path).map_err(|e| ApiError::new(500, e.to_string()))?;
            let mut dst_file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)
                .map_err(|e| ApiError::new(500, e.to_string()))?;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| ApiError::new(500, e.to_string()))?;
            std::io::copy(&mut src_file, &mut dst_file).map_err(|e| ApiError::new(500, e.to_string()))?;
            dst_file.sync_all().map_err(|e| ApiError::new(500, e.to_string()))?;
        }
        {
            let db = redb::Builder::new()
                .set_cache_size(CACHE_SIZE)
                .open(&tmp)
                .map_err(|e| ApiError::bad_request(format!("Invalid backup file {name}: {e}")))?;
            let tx = db.begin_read().map_err(|e| ApiError::bad_request(format!("Invalid backup file {name}: {e}")))?;
            for table in [
                tx.open_table(NAMESPACES).map(drop),
                tx.open_table(LOCAL).map(drop),
                tx.open_table(JOB_HISTORY).map(drop),
                tx.open_table(JOB_TOTALS).map(drop),
            ] {
                match table {
                    Ok(()) | Err(redb::TableError::TableDoesNotExist(_)) => {}
                    Err(e) => return Err(ApiError::bad_request(format!("Invalid backup file {name}: {e}"))),
                }
            }
        }
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| ApiError::new(500, e.to_string()))?;
        std::fs::rename(&tmp, staging_path).map_err(|e| ApiError::new(500, e.to_string()))?;
        Ok(())
    })();

    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Starts the periodic automatic database backup task.
pub fn start(app: &Arc<App>) {
    let interval = app.database.backup_interval;
    let count = app.database.backup_count;
    if interval.is_zero() || count == 0 {
        return;
    }
    let app = app.clone();
    tokio::spawn(async move {
        let mut shutdown = app.shutdown.subscribe();
        // Grace period on startup so boot and NTP settle.
        tokio::select! {
            _ = tokio::time::sleep(STARTUP_BACKUP_GRACE) => {}
            _ = shutdown.changed() => return,
        }
        loop {
            let db = app.clone();
            let dir = app.paths.backup_dir();
            match tokio::task::spawn_blocking(move || {
                maybe_auto_backup(&db.database, &dir, interval, count, SystemTime::now())
            })
            .await
            {
                Ok(Ok(true)) => tracing::info!("Created automatic database backup"),
                Ok(Ok(false)) => {}
                Ok(Err(e)) => tracing::warn!("Automatic database backup failed: {e:#}"),
                Err(e) => tracing::warn!("Automatic database backup task panicked: {e}"),
            }
            tokio::select! {
                _ = tokio::time::sleep(BACKUP_CHECK_INTERVAL) => {}
                _ = shutdown.changed() => return,
            }
        }
    });
}

fn is_auto_backup_name(name: &str) -> bool {
    name.starts_with(AUTO_BACKUP_PREFIX) && name.ends_with(AUTO_BACKUP_SUFFIX)
}

fn collect_auto_backups(backup_dir: &Path) -> Vec<(SystemTime, String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(backup_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.filter_map(|e| e.ok()) {
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_auto_backup_name(&name) {
            continue;
        }
        let mtime = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .or_else(|| parse_auto_backup_timestamp(&name))
            .unwrap_or(UNIX_EPOCH);
        out.push((mtime, name, entry.path()));
    }
    out
}

/// Checks if an automatic backup is due and creates one if `orrery.redb` has changed since the
/// newest auto backup. Prunes only `orrery-auto-*.redb` files beyond `count`.
fn maybe_auto_backup(
    db: &Database,
    backup_dir: &Path,
    interval: Duration,
    count: usize,
    now: SystemTime,
) -> Result<bool> {
    if interval.is_zero() || count == 0 {
        return Ok(false);
    }
    let mut autos = collect_auto_backups(backup_dir);
    autos.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    if let Some((newest_mtime, _, _)) = autos.first() {
        let age = now.duration_since(*newest_mtime).unwrap_or(Duration::ZERO);
        if age < interval {
            return Ok(false);
        }
        let db_mtime = std::fs::metadata(db.path())
            .with_context(|| format!("reading metadata for {}", db.path().display()))?
            .modified()
            .with_context(|| format!("reading mtime for {}", db.path().display()))?;
        if db_mtime <= *newest_mtime {
            return Ok(false);
        }
    }

    let dest = backup_dir.join(format!("{AUTO_BACKUP_PREFIX}{}{AUTO_BACKUP_SUFFIX}", timestamp_at(now)));
    db.backup_sync(&dest)?;

    let mut autos = collect_auto_backups(backup_dir);
    autos.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, _, old_path) in autos.into_iter().skip(count) {
        if let Err(e) = std::fs::remove_file(&old_path) {
            tracing::warn!("Could not prune old automatic backup {}: {e}", old_path.display());
        }
    }
    Ok(true)
}

/// Parses `orrery-auto-YYYYmmdd-HHMMSS.redb` (UTC) into a [`SystemTime`].
fn parse_auto_backup_timestamp(name: &str) -> Option<SystemTime> {
    let stamp = name.strip_prefix(AUTO_BACKUP_PREFIX)?.strip_suffix(AUTO_BACKUP_SUFFIX)?;
    let (date, time) = stamp.split_once('-')?;
    if date.len() != 8 || time.len() != 6 {
        return None;
    }
    let year: i64 = date[0..4].parse().ok()?;
    let month: u32 = date[4..6].parse().ok()?;
    let day: u32 = date[6..8].parse().ok()?;
    let hour: u64 = time[0..2].parse().ok()?;
    let min: u64 = time[2..4].parse().ok()?;
    let sec: u64 = time[4..6].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour >= 24 || min >= 60 || sec >= 60 {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if month > 2 { month as i64 - 3 } else { month as i64 + 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let total_secs = u64::try_from(days).ok()? * 86_400 + hour * 3600 + min * 60 + sec;
    Some(UNIX_EPOCH + Duration::from_secs(total_secs))
}

/// `YYYYmmdd-HHMMSS` in UTC.
pub fn timestamp() -> String {
    timestamp_at(SystemTime::now())
}

fn timestamp_at(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (year, month, day) = crate::logfile::civil(secs / 86400);
    let rem = secs % 86400;
    format!("{year:04}{month:02}{day:02}-{:02}{:02}{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(dir: &Path) -> Database {
        let config = Config::parse("[server]\n").unwrap();
        let paths =
            Paths { data: dir.to_path_buf(), config_file: dir.join("moonraker.conf"), log_file: None, database: None };
        Database::open(&config, &paths).unwrap()
    }

    fn keys(s: &str) -> Vec<String> {
        parse_key(&json!(s)).unwrap()
    }

    #[test]
    fn file_path_precedence() {
        use std::path::PathBuf;

        let dir = Path::new("/data");
        let default_paths =
            Paths { data: dir.to_path_buf(), config_file: dir.join("moonraker.conf"), log_file: None, database: None };
        let empty = Config::parse("[server]\n").unwrap();
        assert_eq!(file(&empty, &default_paths), PathBuf::from("/data/database/orrery.redb"));

        let configured = Config::parse("[database]\ndatabase_path: /custom/db\n").unwrap();
        assert_eq!(file(&configured, &default_paths), PathBuf::from("/custom/db/orrery.redb"));

        let cli_paths = Paths { database: Some(PathBuf::from("/cli/db")), ..default_paths };
        assert_eq!(file(&configured, &cli_paths), PathBuf::from("/cli/db/orrery.redb"));
    }

    #[test]
    fn floats_round_trip() {
        // Without serde_json's float_roundtrip, about one in eight of these came back changed,
        // so stored file times stopped matching and the files were parsed again at each start.
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let times: Vec<f64> = (0..1000).map(|i| 1_749_896_612.408_756_3 + f64::from(i) * 0.000_123_456_7).collect();
        db.local_put("t", "times", &json!(times)).unwrap();
        let items = db.local_items("t").unwrap();
        assert_eq!(items[0].1, json!(times));
    }

    #[test]
    fn nested_keys() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        db.insert_item("t", &keys("a.b.c"), json!(1)).unwrap();
        assert_eq!(db.get_item("t", Some(&keys("a"))).unwrap(), json!({"b": {"c": 1}}));
        db.insert_item("t", &keys("n"), json!(5)).unwrap();
        db.insert_item("t", &keys("n.x"), json!(2)).unwrap();
        assert_eq!(db.get_item("t", Some(&keys("n"))).unwrap(), json!({"x": 2}));
        assert_eq!(db.delete_item("t", &keys("a.b")).unwrap(), json!({"c": 1}));
        assert_eq!(db.get_item("t", Some(&keys("a"))).unwrap_err().status, 404);
        db.delete_item("t", &keys("n")).unwrap();
        assert!(!db.namespaces().contains(&"t".to_owned()));
    }

    #[test]
    fn survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        open(dir.path()).insert_item("t", &keys("k"), json!([1, "two"])).unwrap();
        let db = open(dir.path());
        assert_eq!(db.get_item("t", None).unwrap(), json!({"k": [1, "two"]}));
    }

    #[test]
    fn bad_keys() {
        assert!(parse_key(&json!("a..b")).is_err());
        assert!(parse_key(&json!("")).is_err());
        assert_eq!(parse_key(&json!(["a", "b"])).unwrap(), vec!["a", "b"]);
    }

    #[test]
    fn timestamp_shape() {
        assert_eq!(timestamp().len(), 15);
    }

    #[tokio::test]
    async fn backup_and_writes_are_serialized() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(open(dir.path()));
        let guard = db.write_lock.lock().unwrap();
        let db_writer = db.clone();
        let writer = std::thread::spawn(move || {
            db_writer.history_put(1, &json!({"status": "completed"})).unwrap();
            db_writer.local_put("meta", "k", &json!(42)).unwrap();
            db_writer.totals_save(&[("p".into(), "f".into(), json!(1), json!(2))]).unwrap();
        });
        // While `write_lock` is held, the writer thread cannot commit `history_put`.
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(db.history_get(1).unwrap().is_none());
        drop(guard);
        writer.join().unwrap();
        assert_eq!(db.history_get(1).unwrap(), Some(json!({"status": "completed"})));

        let backup_path = dir.path().join("backup.redb");
        let db_backup = db.clone();
        let backup_dest = backup_path.clone();
        tokio::task::spawn_blocking(move || db_backup.backup_sync(&backup_dest)).await.unwrap().unwrap();
        let backed_up = redb::Database::open(&backup_path).unwrap();
        let tx = backed_up.begin_read().unwrap();
        let table = tx.open_table(JOB_HISTORY).unwrap();
        let row: Value = serde_json::from_slice(table.get((INSTANCE, 1)).unwrap().unwrap().value()).unwrap();
        assert_eq!(row, json!({"status": "completed"}));
    }

    #[test]
    fn backup_sync_is_atomic_and_mode_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        db.insert_item("t", &keys("k"), json!("secret")).unwrap();

        let backup_dir = dir.path().join("backup");
        let backup_path = backup_dir.join("manual.redb");
        db.backup_sync(&backup_path).unwrap();

        let meta = std::fs::metadata(&backup_path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        // No leftover `.tmp-*` files in the backup directory.
        let entries: Vec<String> = std::fs::read_dir(&backup_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["manual.redb"]);
        let backed_up = redb::Database::open(&backup_path).unwrap();
        let tx = backed_up.begin_read().unwrap();
        let table = tx.open_table(NAMESPACES).unwrap();
        let val: Value = serde_json::from_slice(table.get(("t", "k")).unwrap().unwrap().value()).unwrap();
        assert_eq!(val, json!("secret"));
    }

    #[test]
    fn parse_auto_backup_timestamp_round_trips() {
        let t = UNIX_EPOCH + Duration::from_secs(1_765_432_100);
        let name = format!("{AUTO_BACKUP_PREFIX}{}{AUTO_BACKUP_SUFFIX}", timestamp_at(t));
        assert_eq!(parse_auto_backup_timestamp(&name), Some(t));
        assert_eq!(parse_auto_backup_timestamp("orrery-backup-20261211-120000.redb"), None);
    }

    #[test]
    fn auto_backup_creates_skips_unchanged_and_prunes_only_auto() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&backup_dir).unwrap();

        // Manual backup that must never be pruned.
        let manual = backup_dir.join("orrery-backup-20260101-000000.redb");
        db.backup_sync(&manual).unwrap();

        let interval = Duration::from_secs(3600);
        let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        std::fs::OpenOptions::new().write(true).open(db.path()).unwrap().set_modified(t0).unwrap();

        // Disabled when interval == 0 or count == 0.
        assert!(!maybe_auto_backup(&db, &backup_dir, Duration::ZERO, 3, t0).unwrap());
        assert!(!maybe_auto_backup(&db, &backup_dir, interval, 0, t0).unwrap());

        // Creates first auto backup when none exists.
        let t1 = t0 + Duration::from_secs(100);
        assert!(maybe_auto_backup(&db, &backup_dir, interval, 2, t1).unwrap());
        let auto1 = backup_dir.join(format!("{AUTO_BACKUP_PREFIX}{}{AUTO_BACKUP_SUFFIX}", timestamp_at(t1)));
        assert!(auto1.is_file());
        std::fs::OpenOptions::new().write(true).open(&auto1).unwrap().set_modified(t1).unwrap();

        // Skips when newest auto backup is newer than backup_interval.
        let t2 = t1 + Duration::from_secs(1800);
        assert!(!maybe_auto_backup(&db, &backup_dir, interval, 2, t2).unwrap());

        // Skips when backup_interval has elapsed but orrery.redb has not changed since auto1.
        let t3 = t1 + Duration::from_secs(4000);
        assert!(!maybe_auto_backup(&db, &backup_dir, interval, 2, t3).unwrap());

        // When orrery.redb is modified after auto1, creates auto2.
        std::fs::OpenOptions::new()
            .write(true)
            .open(db.path())
            .unwrap()
            .set_modified(t3 - Duration::from_secs(10))
            .unwrap();
        assert!(maybe_auto_backup(&db, &backup_dir, interval, 2, t3).unwrap());
        let auto2 = backup_dir.join(format!("{AUTO_BACKUP_PREFIX}{}{AUTO_BACKUP_SUFFIX}", timestamp_at(t3)));
        std::fs::OpenOptions::new().write(true).open(&auto2).unwrap().set_modified(t3).unwrap();

        // Create a third auto backup with count = 2 -> auto1 is pruned, manual is untouched.
        let t4 = t3 + Duration::from_secs(4000);
        std::fs::OpenOptions::new()
            .write(true)
            .open(db.path())
            .unwrap()
            .set_modified(t4 - Duration::from_secs(10))
            .unwrap();
        assert!(maybe_auto_backup(&db, &backup_dir, interval, 2, t4).unwrap());
        let auto3 = backup_dir.join(format!("{AUTO_BACKUP_PREFIX}{}{AUTO_BACKUP_SUFFIX}", timestamp_at(t4)));

        assert!(!auto1.exists(), "oldest auto backup should be pruned");
        assert!(auto2.is_file());
        assert!(auto3.is_file());
        assert!(manual.is_file(), "manual backup must never be pruned");
    }

    #[test]
    fn apply_pending_restore_replaces_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        db.insert_item("t", &keys("k"), json!("v1")).unwrap();
        let backup = dir.path().join("v1.redb");
        db.backup_sync(&backup).unwrap();

        db.insert_item("t", &keys("k"), json!("v2")).unwrap();
        assert_eq!(db.get_item("t", Some(&keys("k"))).unwrap(), json!("v2"));
        let db_path = db.path().to_path_buf();
        drop(db);

        let staged = restore_staging_path(&db_path);
        atomic_copy_file(&backup, &staged).unwrap();
        assert!(staged.is_file());

        let db = open(dir.path());
        assert!(!staged.exists());
        assert_eq!(db.get_item("t", Some(&keys("k"))).unwrap(), json!("v1"));
    }

    #[test]
    fn database_config_parses_backup_options_and_rejects_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("orrery.toml"),
            log_file: None,
            database: None,
        };

        let mut cfg = Config::parse("[server]\n").unwrap();
        cfg.parse_toml("[database]\nbackup_interval = \"2w\"\nbackup_count = 5\n", Path::new("orrery.toml")).unwrap();
        let db = Database::open(&cfg, &paths).unwrap();
        assert_eq!(db.backup_interval, Duration::from_secs(14 * 86_400));
        assert_eq!(db.backup_count, 5);
        drop(db);

        let mut zero_cfg = Config::parse("[database]\nbackup_interval: 0s\nbackup_count: 0\n").unwrap();
        zero_cfg.parse_toml("[database]\nbackup_interval = 0\n", Path::new("orrery.toml")).unwrap();
        let db = Database::open(&zero_cfg, &paths).unwrap();
        assert_eq!(db.backup_interval, Duration::ZERO);
        assert_eq!(db.backup_count, 0);
        drop(db);

        let mut bad_count = Config::parse("[server]\n").unwrap();
        bad_count.parse_toml("[database]\nbackup_count = -1\n", Path::new("orrery.toml")).unwrap();
        assert!(Database::open(&bad_count, &paths).is_err());

        let mut bad_interval = Config::parse("[server]\n").unwrap();
        bad_interval.parse_toml("[database]\nbackup_interval = \"5x\"\n", Path::new("orrery.toml")).unwrap();
        assert!(Database::open(&bad_interval, &paths).is_err());
    }

    #[tokio::test]
    async fn list_ignores_dotfiles_and_restore_validates_and_stages() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("moonraker.conf"),
            log_file: None,
            database: None,
        };
        let app = App::new(Config::parse("[server]\n").unwrap(), paths).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let conn = app.add_client(tx, crate::server::Peer::default(), crate::auth::Access::admin("test"));

        let backup_dir = app.paths.backup_dir();
        std::fs::create_dir_all(&backup_dir).unwrap();
        std::fs::write(backup_dir.join(".tmp-partial"), b"partial").unwrap();
        std::fs::write(backup_dir.join("corrupt.redb"), b"not-a-redb-file").unwrap();
        app.database.backup_sync(&backup_dir.join("good.redb")).unwrap();

        // list ignores dotfiles.
        let list_msg = json!({"jsonrpc": "2.0", "method": "server.database.list", "id": 1}).to_string();
        let list_reply: Value =
            serde_json::from_str(&app.dispatch_jsonrpc(&list_msg, Some(conn)).await.unwrap()).unwrap();
        assert_eq!(list_reply["result"]["backups"], json!(["corrupt.redb", "good.redb"]));

        let admin = crate::auth::Access::admin("test");
        let call_restore = |filename: &str| {
            let mut args = Map::new();
            args.insert("filename".into(), json!(filename));
            app.call_method(&admin, "server.database.restore", args)
        };

        // Missing file -> 404.
        let err = call_restore("missing.redb").await.unwrap_err();
        assert_eq!(err.status, 404);

        // Path traversal -> 400.
        let err = call_restore("../evil.redb").await.unwrap_err();
        assert_eq!(err.status, 400);

        // Corrupt file -> 400.
        let err = call_restore("corrupt.redb").await.unwrap_err();
        assert_eq!(err.status, 400);

        // Printing and paused states -> restore is 400, post_backup is still allowed.
        app.klippy.set_state_for_test(KlippyState::Ready);
        app.job_state.set_stats_for_test(json!({"state": "printing"}).as_object().unwrap().clone());
        let err = call_restore("good.redb").await.unwrap_err();
        assert_eq!(err.status, 400);
        assert!(err.message.contains("while printing"));

        let mut backup_args = Map::new();
        backup_args.insert("filename".into(), json!("while-printing.redb"));
        let backup_reply = app.call_method(&admin, "server.database.post_backup", backup_args).await.unwrap();
        assert!(backup_reply.get("backup_path").is_some(), "{backup_reply}");

        app.job_state.set_stats_for_test(json!({"state": "paused"}).as_object().unwrap().clone());
        let err = call_restore("good.redb").await.unwrap_err();
        assert_eq!(err.status, 400);
        assert!(err.message.contains("while printing"));

        // Idle -> stages restore with 0o600 permissions and triggers restart.
        app.job_state.set_stats_for_test(json!({"state": "standby"}).as_object().unwrap().clone());
        let ok_reply = call_restore("good.redb").await.unwrap();
        assert!(ok_reply.get("backup_path").is_some(), "{ok_reply}");

        let staged = restore_staging_path(app.database.path());
        assert!(staged.is_file());
        assert_eq!(std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777, 0o600);
        tokio::time::timeout(Duration::from_secs(1), app.restart.notified()).await.unwrap();
    }
}
