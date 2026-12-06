//! Orrery's own edits to `orrery.toml` (docs/design/2026-11-29-key-management.md, "The edit").
//!
//! An edit changes one thing and keeps the rest of the file as it is, comments included. It's
//! refused when `[server] config_edits` is false, or when the file changed since Orrery read
//! it: then the file and the settings in use agree, and after the edit the only difference is
//! the one change, which the caller applies at once. The edited text is read back as at startup
//! and must give the same settings apart from that change. It's written to a temporary file
//! that's renamed over the old one.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::Value;
use sha2::{Digest, Sha256};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, TableLike};

use crate::api::ApiError;
use crate::config::Config;

/// A SHA-256 of a config file's text.
pub fn digest(text: &[u8]) -> [u8; 32] {
    Sha256::digest(text).into()
}

/// A change to `[authorization.keys]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyChange<'a> {
    /// Adds a name to a role's list.
    Add { name: &'a str, role: &'a str },
    /// Takes a name out of its role's list.
    Remove { name: &'a str },
    /// Moves a name to another role's list.
    Move { name: &'a str, role: &'a str },
}

pub struct ConfigEdits {
    /// `orrery.toml`, or where it would be. `None` only in tests that build a config from text.
    path: Option<PathBuf>,
    enabled: bool,
    /// The digest of the file as Orrery last read or wrote it, or `None` when there was no file.
    /// Held for the whole edit, so edits don't overlap.
    digest: Mutex<Option<[u8; 32]>>,
}

/// An owned change to `[authorization.keys]`, for async callers offloading via `spawn_blocking`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnedKeyChange {
    Add { name: String, role: String },
    Remove { name: String },
    Move { name: String, role: String },
}

impl ConfigEdits {
    /// Reads `[server] config_edits`, from `orrery.toml` only: Moonraker has no such option.
    pub fn new(config: &Config) -> anyhow::Result<Self> {
        let enabled = if config.toml_has("server", "config_edits") {
            config.section("server").get_bool("config_edits", true)?
        } else {
            true
        };
        let (path, digest) = match config.toml_source() {
            Some((path, digest)) => (Some(path.to_path_buf()), digest),
            None => (None, None),
        };
        Ok(Self { path, enabled, digest: Mutex::new(digest) })
    }

    /// Whether Orrery may edit the config's contents.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Refuses when Orrery may not edit the config's contents.
    pub fn check_enabled(&self) -> Result<(), ApiError> {
        if self.enabled {
            return Ok(());
        }
        Err(ApiError::bad_request(
            "Orrery doesn't edit orrery.toml: [server] config_edits is false. Edit orrery.toml by hand, then restart \
             Orrery.",
        ))
    }

    /// Makes a change to `[authorization.keys]` in `orrery.toml`. Returns the role the name
    /// was listed under before, if any.
    pub fn edit_keys(&self, change: KeyChange) -> Result<Option<String>, ApiError> {
        self.check_enabled()?;
        let Some(path) = &self.path else {
            return Err(ApiError::bad_request("Orrery has no orrery.toml to edit"));
        };
        let mut known = self.digest.lock().expect("config digest lock");
        let old = read_unchanged(path, *known)?;
        let new = edit_keys_text(old.as_deref().unwrap_or(""), change)?;
        let before = new.before.clone();
        write_unchanged(path, *known, &new.text)?;
        *known = Some(digest(new.text.as_bytes()));
        Ok(before)
    }

    /// Offloads [`Self::edit_keys`] to Tokio's blocking thread pool.
    pub async fn edit_keys_async(
        app: &std::sync::Arc<crate::server::App>,
        change: OwnedKeyChange,
    ) -> Result<Option<String>, ApiError> {
        let app = app.clone();
        tokio::task::spawn_blocking(move || {
            let borrowed = match &change {
                OwnedKeyChange::Add { name, role } => KeyChange::Add { name, role },
                OwnedKeyChange::Remove { name } => KeyChange::Remove { name },
                OwnedKeyChange::Move { name, role } => KeyChange::Move { name, role },
            };
            app.config_edits.edit_keys(borrowed)
        })
        .await
        .map_err(|e| ApiError::new(500, e.to_string()))?
    }
}

/// The text of the file, after checking that it's what Orrery read: `None` when there's no file
/// and there was none.
fn read_unchanged(path: &Path, known: Option<[u8; 32]>) -> Result<Option<String>, ApiError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(ApiError::new(500, format!("Orrery can't read {}: {e}", path.display()))),
    };
    if text.as_deref().map(|t| digest(t.as_bytes())) != known {
        return Err(changed());
    }
    Ok(text)
}

fn changed() -> ApiError {
    ApiError::new(409, "orrery.toml changed since Orrery started. Restart Orrery to load it, then try again.")
}

/// Writes `text` to a temporary file beside `path`, and renames it over `path` if the file is
/// still the one Orrery read. The new file keeps the old one's mode. A link is followed, so the
/// file it points to is replaced, not the link.
fn write_unchanged(path: &Path, known: Option<[u8; 32]>, text: &str) -> Result<(), ApiError> {
    let fail =
        |what: &str, e: std::io::Error| ApiError::new(500, format!("Orrery can't {what} {}: {e}", path.display()));
    let target = match std::fs::canonicalize(path) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(e) => return Err(fail("find", e)),
    };
    let dir = target.parent().unwrap_or(Path::new("."));
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = dir.join(format!(".{name}.orrery-edit"));
    let result = (|| {
        let mut file = std::fs::File::create(&tmp).map_err(|e| fail("write beside", e))?;
        file.write_all(text.as_bytes()).and_then(|()| file.sync_all()).map_err(|e| fail("write beside", e))?;
        if let Ok(meta) = std::fs::metadata(&target) {
            std::fs::set_permissions(&tmp, meta.permissions()).map_err(|e| fail("write beside", e))?;
        }
        // Checked again, as close to the rename as it can be.
        read_unchanged(&target, known)?;
        std::fs::rename(&tmp, &target).map_err(|e| fail("replace", e))?;
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Edits a single section in `orrery.toml` offline (for CLI / installer scripts).
/// Respects `[server] config_edits = false`. Returns `true` if the file was modified.
pub fn edit_section_file(path: &Path, section: &str, input: &str, merge: bool) -> anyhow::Result<bool> {
    let segments: Vec<&str> = section.split('.').collect();
    if segments.is_empty() || segments.iter().any(|s| s.is_empty() || s.chars().any(char::is_whitespace)) {
        anyhow::bail!("invalid section name {section:?}");
    }

    let old_text = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => anyhow::bail!("Orrery can't read {}: {e}", path.display()),
    };
    let known = old_text.as_deref().map(|t| digest(t.as_bytes()));

    if let Some(text) = &old_text {
        let mut config = Config::default();
        config.parse_toml(text, path)?;
        ConfigEdits::new(&config)?
            .check_enabled()
            .map_err(|e| anyhow::anyhow!("{}", e.message))?;
    }

    let section_table = parse_section_input(section, &segments, input)?;
    let mut doc: DocumentMut = old_text
        .as_deref()
        .unwrap_or("")
        .parse()
        .map_err(|e| anyhow::anyhow!("{} isn't valid TOML: {e}", path.display()))?;

    apply_section_edit(&mut doc, section, &segments, section_table, merge)?;
    let new_text = doc.to_string();

    if old_text.as_deref() == Some(new_text.as_str()) {
        return Ok(false);
    }

    let mut check_cfg = Config::default();
    check_cfg.parse_toml(&new_text, path)?;
    ConfigEdits::new(&check_cfg)?;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| anyhow::anyhow!("Orrery can't create {}: {e}", parent.display()))?;
    }
    write_unchanged(path, known, &new_text).map_err(|e| anyhow::anyhow!("{}", e.message))?;
    Ok(true)
}

fn parse_section_input(section: &str, segments: &[&str], input: &str) -> anyhow::Result<Table> {
    let doc: DocumentMut = input.parse().map_err(|e| anyhow::anyhow!("input isn't valid TOML: {e}"))?;
    if let Some(tbl) = extract_wrapped(doc.as_table(), segments) {
        return Ok(tbl);
    }
    if doc.as_table().iter().any(|(_, item)| item.is_table()) {
        anyhow::bail!("input must only contain [{section}] (multi-section editing is not allowed)");
    }
    Ok(doc.as_table().clone())
}

fn extract_wrapped(mut table: &Table, segments: &[&str]) -> Option<Table> {
    for (i, &seg) in segments.iter().enumerate() {
        if table.len() != 1 {
            return None;
        }
        let item = table.get(seg)?;
        let sub = item.as_table()?;
        if i + 1 == segments.len() {
            return Some(sub.clone());
        }
        table = sub;
    }
    None
}

fn apply_section_edit(
    doc: &mut DocumentMut,
    section: &str,
    segments: &[&str],
    new_table: Table,
    merge: bool,
) -> anyhow::Result<()> {
    let mut current: &mut dyn TableLike = doc.as_table_mut();
    for &seg in &segments[..segments.len() - 1] {
        if !current.contains_key(seg) {
            let mut implicit = Table::new();
            implicit.set_implicit(true);
            current.insert(seg, Item::Table(implicit));
        }
        current = current
            .get_mut(seg)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| anyhow::anyhow!("orrery.toml's {seg} isn't a table"))?;
    }
    let last = segments[segments.len() - 1];
    if merge && let Some(existing) = current.get_mut(last) {
        let target = existing
            .as_table_like_mut()
            .ok_or_else(|| anyhow::anyhow!("orrery.toml's [{section}] isn't a table"))?;
        for (k, v) in new_table.iter() {
            target.insert(k, v.clone());
        }
        return Ok(());
    }
    current.insert(last, Item::Table(new_table));
    Ok(())
}

/// An edited `orrery.toml`, with the role the name had before.
#[derive(Debug)]
struct Edited {
    text: String,
    before: Option<String>,
}

/// Makes `change` in the text of `orrery.toml`, and checks the result: it must read as at
/// startup, and give the same settings apart from the change.
fn edit_keys_text(text: &str, change: KeyChange) -> Result<Edited, ApiError> {
    let invalid = |e: &dyn std::fmt::Display| ApiError::bad_request(format!("orrery.toml isn't valid TOML: {e}"));
    let mut doc: DocumentMut = text.parse().map_err(|e| invalid(&e))?;
    let lists = key_lists(text)?;
    let name = match change {
        KeyChange::Add { name, .. } | KeyChange::Remove { name } | KeyChange::Move { name, .. } => name,
    };
    let before = lists.get(name).cloned();
    let mut expected = lists.clone();
    match change {
        KeyChange::Add { role, .. } => {
            if let Some(old) = &before {
                return Err(ApiError::bad_request(format!(
                    "The key {name} is already listed under {old} in orrery.toml."
                )));
            }
            add(&mut doc, name, role)?;
            expected.insert(name.to_owned(), role.to_owned());
        }
        KeyChange::Remove { .. } => {
            if before.is_none() {
                return Err(not_listed(name));
            }
            remove(&mut doc, name)?;
            expected.remove(name);
        }
        KeyChange::Move { role, .. } => match &before {
            None => return Err(not_listed(name)),
            Some(old) if old == role => return Ok(Edited { text: text.to_owned(), before }),
            Some(_) => {
                remove(&mut doc, name)?;
                add(&mut doc, name, role)?;
                expected.insert(name.to_owned(), role.to_owned());
            }
        },
    }
    let new = doc.to_string();
    let check = |what: &str| {
        ApiError::new(500, format!("Orrery didn't write orrery.toml: the edited file {what}. Edit it by hand instead."))
    };
    if key_lists(&new).map_err(|_| check("doesn't read back"))? != expected {
        return Err(check("doesn't list the keys it should"));
    }
    if without_keys(text)? != without_keys(&new).map_err(|_| check("doesn't read back"))? {
        return Err(check("changes more than the keys"));
    }
    Ok(Edited { text: new, before })
}

fn not_listed(name: &str) -> ApiError {
    ApiError::not_found(format!("orrery.toml's [authorization.keys] doesn't list a key named {name}"))
}

/// `[authorization.keys]` as Orrery reads it at startup: each name with its role.
fn key_lists(text: &str) -> Result<BTreeMap<String, String>, ApiError> {
    let mut config = Config::default();
    config.parse_toml(text, Path::new("orrery.toml")).map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    let mut lists = BTreeMap::new();
    for (role, names) in config.section_json("authorization keys").unwrap_or_default() {
        let names = match names {
            Value::Array(items) => items,
            other => vec![other],
        };
        for name in names {
            if let Some(name) = name.as_str() {
                lists.insert(name.to_owned(), role.clone());
            }
        }
    }
    Ok(lists)
}

/// The whole file without `[authorization.keys]`, to check that an edit changed nothing else.
fn without_keys(text: &str) -> Result<toml::Table, ApiError> {
    let mut table: toml::Table =
        toml::from_str(text).map_err(|e| ApiError::bad_request(format!("orrery.toml isn't valid TOML: {e}")))?;
    if let Some(toml::Value::Table(auth)) = table.get_mut("authorization") {
        auth.remove("keys");
        if auth.is_empty() {
            table.remove("authorization");
        }
    }
    Ok(table)
}

/// `[authorization.keys]`, made if it isn't there: as a table of its own, or inline when
/// `authorization` is an inline table. Also says whether it's inline.
fn keys_table(doc: &mut DocumentMut) -> Result<(&mut dyn TableLike, bool), ApiError> {
    let not_table = |what: &str| ApiError::bad_request(format!("orrery.toml's {what} isn't a table"));
    let root = doc.as_table_mut();
    if !root.contains_key("authorization") {
        let mut auth = Table::new();
        auth.set_implicit(true);
        root.insert("authorization", Item::Table(auth));
    }
    let auth = root.get_mut("authorization").expect("just made");
    let inline = auth.is_inline_table();
    let dotted = auth.as_table().is_some_and(Table::is_dotted);
    let auth = auth.as_table_like_mut().ok_or_else(|| not_table("authorization"))?;
    if !auth.contains_key("keys") {
        let keys = if inline {
            Item::Value(InlineTable::new().into())
        } else {
            let mut keys = Table::new();
            keys.set_dotted(dotted);
            Item::Table(keys)
        };
        auth.insert("keys", keys);
    }
    let keys = auth.get_mut("keys").expect("just made");
    let inline = keys.is_inline_table();
    Ok((keys.as_table_like_mut().ok_or_else(|| not_table("[authorization.keys]"))?, inline))
}

/// Adds `name` at the end of `role`'s list. A single name becomes a list, and a role without
/// a list gets one, at the end of the table.
fn add(doc: &mut DocumentMut, name: &str, role: &str) -> Result<(), ApiError> {
    let (keys, inline) = keys_table(doc)?;
    match keys.get_mut(role).and_then(Item::as_value_mut) {
        Some(toml_edit::Value::Array(list)) => push(list, name),
        Some(value @ toml_edit::Value::String(_)) => {
            let old = value.as_str().unwrap_or_default().to_owned();
            let decor = value.decor().clone();
            let mut list = Array::new();
            list.push(old);
            list.push(name);
            *list.decor_mut() = decor;
            *value = toml_edit::Value::Array(list);
        }
        Some(_) => {
            return Err(ApiError::bad_request(format!("orrery.toml's [authorization.keys] {role} isn't a list")));
        }
        None => {
            let mut list = Array::new();
            list.push(name);
            // In an inline table, the space before the `}` is the last value's: it moves to
            // the new last one.
            let space = if inline {
                keys.iter_mut().last().and_then(|(_, item)| item.as_value_mut()).map(|v| {
                    let suffix = v.decor().suffix().and_then(|s| s.as_str()).unwrap_or_default().to_owned();
                    v.decor_mut().set_suffix("");
                    suffix
                })
            } else {
                None
            };
            let mut value = toml_edit::Value::Array(list);
            if let Some(space) = space {
                value.decor_mut().set_suffix(space);
            }
            keys.insert(role, Item::Value(value));
        }
    }
    Ok(())
}

/// Adds a name to a list, laid out as the list's last item is: on a line of its own in a list
/// written one name per line.
fn push(list: &mut Array, name: &str) {
    // A first item has no space before it, so it shows the layout only on lines of its own.
    let last = list
        .iter()
        .last()
        .filter(|v| list.len() > 1 || v.decor().prefix().and_then(|p| p.as_str()).is_some_and(|p| p.contains('\n')))
        .map(|v| v.decor().clone());
    list.push(name);
    if let (Some(decor), Some(new)) = (last, list.iter_mut().last()) {
        *new.decor_mut() = decor;
    }
}

/// Takes `name` out of its role's list. A list left empty stays, as `role = []`, so comments
/// around it stay where they are.
fn remove(doc: &mut DocumentMut, name: &str) -> Result<(), ApiError> {
    let (keys, _) = keys_table(doc)?;
    for (_, item) in keys.iter_mut() {
        let Some(value) = item.as_value_mut() else { continue };
        match value {
            toml_edit::Value::Array(list) => {
                let first = list.iter().next().map(|v| v.decor().clone());
                list.retain(|v| v.as_str() != Some(name));
                // The new first item takes the old first one's layout: `["a", "b"]` without
                // "a" is `["b"]`, not `[ "b"]`.
                if let (Some(decor), Some(v)) = (first, list.iter_mut().next()) {
                    *v.decor_mut() = decor;
                }
            }
            toml_edit::Value::String(s) if s.value() == name => {
                let mut list = Array::new();
                *list.decor_mut() = value.decor().clone();
                *value = toml_edit::Value::Array(list);
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(text: &str, change: KeyChange) -> String {
        edit_keys_text(text, change).unwrap().text
    }

    const ADD: KeyChange = KeyChange::Add { name: "printerdash", role: "viewer" };

    #[test]
    fn adds_to_a_list_keeping_comments() {
        let text = "# Keys.\n[authorization.keys]\noperator = [\"homeassistant\"] # the house\nviewer = [\"dashboard\"]\n\n[server]\nport = 7125\n";
        assert_eq!(
            edit(text, ADD),
            "# Keys.\n[authorization.keys]\noperator = [\"homeassistant\"] # the house\nviewer = [\"dashboard\", \"printerdash\"]\n\n[server]\nport = 7125\n"
        );
    }

    #[test]
    fn a_single_name_becomes_a_list() {
        let text = "[authorization.keys]\nviewer = \"dashboard\" # hall\n";
        assert_eq!(edit(text, ADD), "[authorization.keys]\nviewer = [\"dashboard\", \"printerdash\"] # hall\n");
    }

    #[test]
    fn a_list_one_name_per_line_gets_a_line() {
        let text = "[authorization.keys]\nviewer = [\n    \"dashboard\",\n]\n";
        assert_eq!(edit(text, ADD), "[authorization.keys]\nviewer = [\n    \"dashboard\",\n    \"printerdash\",\n]\n");
    }

    #[test]
    fn a_missing_role_table_or_file_is_added() {
        assert_eq!(
            edit("[authorization.keys]\noperator = [\"ha\"]\n", ADD),
            "[authorization.keys]\noperator = [\"ha\"]\nviewer = [\"printerdash\"]\n"
        );
        assert_eq!(
            edit("# Mine.\n[server]\nport = 7125\n", ADD),
            "# Mine.\n[server]\nport = 7125\n\n[authorization.keys]\nviewer = [\"printerdash\"]\n"
        );
        assert_eq!(
            edit("[authorization]\nforce_logins = true\n", ADD),
            "[authorization]\nforce_logins = true\n\n[authorization.keys]\nviewer = [\"printerdash\"]\n"
        );
        assert_eq!(edit("", ADD), "[authorization.keys]\nviewer = [\"printerdash\"]\n");
    }

    #[test]
    fn dotted_and_inline_tables_stay_so() {
        assert_eq!(
            edit("authorization.keys.operator = [\"ha\"]\n", ADD),
            "authorization.keys.operator = [\"ha\"]\nauthorization.keys.viewer = [\"printerdash\"]\n"
        );
        assert_eq!(
            edit("authorization = { keys = { operator = [\"ha\"] } }\n", ADD),
            "authorization = { keys = { operator = [\"ha\"], viewer = [\"printerdash\"] } }\n"
        );
    }

    #[test]
    fn removes_and_moves() {
        let text = "[authorization.keys]\n# Dashboards.\nviewer = [\"dashboard\", \"printerdash\"]\noperator = \"ha\" # the house\n";
        assert_eq!(
            edit(text, KeyChange::Remove { name: "dashboard" }),
            "[authorization.keys]\n# Dashboards.\nviewer = [\"printerdash\"]\noperator = \"ha\" # the house\n"
        );
        assert_eq!(
            edit(text, KeyChange::Remove { name: "ha" }),
            "[authorization.keys]\n# Dashboards.\nviewer = [\"dashboard\", \"printerdash\"]\noperator = [] # the house\n"
        );
        let moved = edit_keys_text(text, KeyChange::Move { name: "printerdash", role: "operator" }).unwrap();
        assert_eq!(moved.before.as_deref(), Some("viewer"));
        assert_eq!(
            moved.text,
            "[authorization.keys]\n# Dashboards.\nviewer = [\"dashboard\"]\noperator = [\"ha\", \"printerdash\"] # the house\n"
        );
        // A move to the role the key has changes nothing.
        assert_eq!(edit(text, KeyChange::Move { name: "printerdash", role: "viewer" }), text);
    }

    #[test]
    fn refuses_what_it_cant_do() {
        let text = "[authorization.keys]\noperator = [\"ha\"]\n";
        let refused = |change| edit_keys_text(text, change).unwrap_err();
        assert_eq!(refused(KeyChange::Add { name: "ha", role: "viewer" }).status, 400);
        assert_eq!(refused(KeyChange::Remove { name: "nobody" }).status, 404);
        assert_eq!(refused(KeyChange::Move { name: "nobody", role: "admin" }).status, 404);
        assert_eq!(edit_keys_text("[authorization.keys]\nviewer = 3\n", ADD).unwrap_err().status, 400);
        assert_eq!(edit_keys_text("not toml", ADD).unwrap_err().status, 400);
    }

    fn config_edits(dir: &Path, toml: Option<&str>) -> (ConfigEdits, PathBuf) {
        let path = dir.join("orrery.toml");
        let mut config = Config::default();
        match toml {
            Some(text) => {
                std::fs::write(&path, text).unwrap();
                config.load_toml(&path).unwrap();
            }
            None => config.set_missing_toml(&path),
        }
        (ConfigEdits::new(&config).unwrap(), path)
    }

    #[test]
    fn edits_the_file_until_someone_else_does() {
        let dir = tempfile::tempdir().unwrap();
        let (edits, path) = config_edits(dir.path(), Some("[authorization.keys]\noperator = [\"ha\"]\n"));
        assert_eq!(edits.edit_keys(ADD).unwrap(), None);
        // A second edit works too: Orrery knows the file it wrote.
        assert_eq!(
            edits.edit_keys(KeyChange::Move { name: "printerdash", role: "admin" }).unwrap().as_deref(),
            Some("viewer")
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[authorization.keys]\noperator = [\"ha\"]\nviewer = []\nadmin = [\"printerdash\"]\n"
        );
        std::fs::write(&path, "[authorization.keys]\n").unwrap();
        assert_eq!(edits.edit_keys(KeyChange::Remove { name: "printerdash" }).unwrap_err().status, 409);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[authorization.keys]\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "no temporary file left");
    }

    #[test]
    fn makes_a_file_that_wasnt_there() {
        let dir = tempfile::tempdir().unwrap();
        let (edits, path) = config_edits(dir.path(), None);
        edits.edit_keys(ADD).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[authorization.keys]\nviewer = [\"printerdash\"]\n");

        // One that appeared after Orrery started is someone else's.
        let dir = tempfile::tempdir().unwrap();
        let (edits, path) = config_edits(dir.path(), None);
        std::fs::write(&path, "").unwrap();
        assert_eq!(edits.edit_keys(ADD).unwrap_err().status, 409);
    }

    #[test]
    fn config_edits_false_refuses_every_edit() {
        let dir = tempfile::tempdir().unwrap();
        let (edits, path) = config_edits(dir.path(), Some("[server]\nconfig_edits = false\n"));
        assert!(!edits.enabled());
        let e = edits.edit_keys(ADD).unwrap_err();
        assert!(e.message.contains("config_edits is false"), "{}", e.message);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[server]\nconfig_edits = false\n");
    }

    #[test]
    fn keeps_the_mode_and_follows_links() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.toml");
        std::fs::write(&real, "").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("orrery.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut config = Config::default();
        config.load_toml(&link).unwrap();
        ConfigEdits::new(&config).unwrap().edit_keys(ADD).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "[authorization.keys]\nviewer = [\"printerdash\"]\n");
        assert_eq!(std::fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn edit_section_file_supports_replace_and_merge_and_rejects_multi_section() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orrery.toml");
        std::fs::write(&path, "# Keep this comment.\n[server]\nport = 7125\n").unwrap();

        // Bare options create a new section.
        let changed = edit_section_file(
            &path,
            "update_manager.crowsnest",
            "type = \"git_repo\"\npath = \"~/crowsnest\"\n",
            false,
        )
        .unwrap();
        assert!(changed);
        // Idempotent when run again with same content.
        let changed_again = edit_section_file(
            &path,
            "update_manager.crowsnest",
            "type = \"git_repo\"\npath = \"~/crowsnest\"\n",
            false,
        )
        .unwrap();
        assert!(!changed_again);

        // Merge keeps existing keys and updates/adds new ones.
        edit_section_file(
            &path,
            "update_manager.crowsnest",
            "[update_manager.crowsnest]\nchannel = \"dev\"\n",
            true,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# Keep this comment."));
        let tbl: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(tbl["update_manager"]["crowsnest"]["type"].as_str(), Some("git_repo"));
        assert_eq!(tbl["update_manager"]["crowsnest"]["channel"].as_str(), Some("dev"));

        // Replace drops old keys in that section.
        edit_section_file(&path, "update_manager.crowsnest", "type = \"executable\"\n", false).unwrap();
        let tbl: toml::Table = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(tbl["update_manager"]["crowsnest"]["type"].as_str(), Some("executable"));
        assert!(tbl["update_manager"]["crowsnest"].get("channel").is_none());

        // Rejects multi-section and wrong-section inputs.
        assert!(
            edit_section_file(&path, "server", "[server]\nport = 7126\n[file_manager]\nqueue_gcode_uploads = true\n", false)
                .is_err()
        );
        assert!(edit_section_file(&path, "server", "[file_manager]\nqueue_gcode_uploads = true\n", false).is_err());
        assert!(edit_section_file(&path, "", "port = 7126\n", false).is_err());
        assert!(edit_section_file(&path, "a..b", "port = 7126\n", false).is_err());
    }

    #[test]
    fn edit_section_file_respects_config_edits_false() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orrery.toml");
        std::fs::write(&path, "[server]\nconfig_edits = false\nport = 7125\n").unwrap();
        let err = edit_section_file(&path, "update_manager.crowsnest", "type = \"git_repo\"\n", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("config_edits is false"), "{err}");
    }
}
