//! `orrery config upgrade`: upgrades `orrery.toml` and converts supported `moonraker.conf`
//! options into it, without version numbers.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use toml_edit::{DocumentMut, Item, Table};

use crate::config::Config;
use crate::config_edit::{ConfigEdits, digest};

#[derive(Debug)]
pub struct UpgradeReport {
    pub changes: Vec<String>,
    pub upgraded_toml: String,
    pub wrote: bool,
    pub backup_path: Option<PathBuf>,
}

/// Runs `orrery config upgrade`.
///
/// When `moonraker_conf` is `Some` (and `[moonraker_compat] enabled` is not `false` in
/// `orrery.toml`), supported Moonraker options are converted and merged into `orrery.toml`.
/// When `dry_run` is `false`, writes `orrery.toml.bak` (if `orrery.toml` existed) and replaces
/// `orrery.toml` atomically.
pub fn run(toml_path: &Path, moonraker_conf: Option<&Path>, dry_run: bool) -> Result<UpgradeReport> {
    let old_text = match std::fs::read_to_string(toml_path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => bail!("Orrery can't read {}: {e}", toml_path.display()),
    };
    let known_digest = old_text.as_deref().map(|t| digest(t.as_bytes()));

    let old_table: toml::Table = match &old_text {
        Some(text) => toml::from_str(text).with_context(|| format!("{} isn't valid TOML", toml_path.display()))?,
        None => toml::Table::new(),
    };

    let moonraker_disabled = old_table
        .get("moonraker_compat")
        .and_then(|t| t.get("enabled"))
        .and_then(toml::Value::as_bool)
        == Some(false);

    let mut config = match moonraker_conf {
        Some(mc) if !moonraker_disabled => Config::load_optional(mc)?,
        _ => Config::default(),
    };
    if let Some(text) = &old_text {
        config.parse_toml(text, toml_path)?;
    }

    let edits = ConfigEdits::new(&config)?;
    if !dry_run {
        edits.check_enabled().map_err(|e| anyhow::anyhow!("{}", e.message))?;
    }

    let merged = config.merged_toml()?;
    let mut changes = Vec::new();
    diff_tables("", &old_table, &merged, &mut changes);

    if changes.is_empty() {
        return Ok(UpgradeReport {
            changes,
            upgraded_toml: old_text.unwrap_or_default(),
            wrote: false,
            backup_path: None,
        });
    }

    let upgraded_toml = match &old_text {
        Some(text) => {
            let mut doc: DocumentMut =
                text.parse().with_context(|| format!("{} isn't valid TOML", toml_path.display()))?;
            sync_table(doc.as_table_mut(), &merged)?;
            doc.to_string()
        }
        None => table_to_toml_string(&merged)?,
    };

    let mut verify = Config::default();
    verify.parse_toml(&upgraded_toml, toml_path)?;

    if dry_run {
        return Ok(UpgradeReport { changes, upgraded_toml, wrote: false, backup_path: None });
    }

    let backup_path = write_with_backup(toml_path, known_digest, old_text.as_deref(), &upgraded_toml)?;
    Ok(UpgradeReport { changes, upgraded_toml, wrote: true, backup_path })
}

fn diff_tables(prefix: &str, old: &toml::Table, new: &toml::Table, changes: &mut Vec<String>) {
    for (k, new_val) in new {
        let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        match (old.get(k), new_val) {
            (None, toml::Value::Table(nt)) => {
                if nt.is_empty() {
                    changes.push(format!("+ [{path}]"));
                } else {
                    diff_tables(&path, &toml::Table::new(), nt, changes);
                }
            }
            (None, val) => {
                let s = format_toml_val(val);
                if prefix.is_empty() {
                    changes.push(format!("+ {k} = {s}"));
                } else {
                    changes.push(format!("+ [{prefix}] {k} = {s}"));
                }
            }
            (Some(toml::Value::Table(ot)), toml::Value::Table(nt)) => {
                diff_tables(&path, ot, nt, changes);
            }
            (Some(old_val), new_val) if old_val != new_val => {
                let old_s = format_toml_val(old_val);
                let new_s = format_toml_val(new_val);
                if prefix.is_empty() {
                    changes.push(format!("~ {k}: {old_s} -> {new_s}"));
                } else {
                    changes.push(format!("~ [{prefix}] {k}: {old_s} -> {new_s}"));
                }
            }
            _ => {}
        }
    }
    for (k, old_val) in old {
        if new.contains_key(k) {
            continue;
        }
        let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        match old_val {
            toml::Value::Table(ot) if !ot.is_empty() => {
                diff_tables(&path, ot, &toml::Table::new(), changes);
            }
            toml::Value::Table(_) => {
                changes.push(format!("- [{path}]"));
            }
            _ => {
                if prefix.is_empty() {
                    changes.push(format!("- {k}"));
                } else {
                    changes.push(format!("- [{prefix}] {k}"));
                }
            }
        }
    }
}

pub(crate) fn table_to_toml_string(table: &toml::Table) -> Result<String> {
    let mut doc = DocumentMut::new();
    sync_table(doc.as_table_mut(), table)?;
    Ok(doc.to_string())
}

fn format_toml_val(val: &toml::Value) -> String {
    toml_value_to_edit_value(val).map_or_else(|_| format!("{val:?}"), |v| v.to_string())
}

fn sync_table(doc_tbl: &mut Table, target: &toml::Table) -> Result<()> {
    let keys_to_remove: Vec<String> =
        doc_tbl.iter().filter(|(k, _)| !target.contains_key(*k)).map(|(k, _)| k.to_owned()).collect();
    for k in keys_to_remove {
        doc_tbl.remove(&k);
    }

    for (k, val) in target {
        match val {
            toml::Value::Table(sub) => {
                let existing_is_table = doc_tbl.get(k).is_some_and(Item::is_table);
                if !existing_is_table {
                    let mut new_tbl = Table::new();
                    if sub.values().all(|v| v.is_table()) && !sub.is_empty() {
                        new_tbl.set_implicit(true);
                    }
                    doc_tbl.insert(k, Item::Table(new_tbl));
                }
                if let Some(Item::Table(sub_doc)) = doc_tbl.get_mut(k) {
                    sync_table(sub_doc, sub)?;
                }
            }
            other => {
                let item = toml_value_to_item(other)?;
                let unchanged = doc_tbl
                    .get(k)
                    .and_then(|existing| existing.as_value())
                    .and_then(|v| toml::from_str::<toml::Table>(&format!("v = {v}")).ok())
                    .and_then(|mut t| t.remove("v"))
                    .is_some_and(|parsed| parsed == *other);
                if !unchanged {
                    doc_tbl.insert(k, item);
                }
            }
        }
    }
    Ok(())
}

fn toml_value_to_item(val: &toml::Value) -> Result<Item> {
    Ok(Item::Value(toml_value_to_edit_value(val)?))
}

fn toml_value_to_edit_value(val: &toml::Value) -> Result<toml_edit::Value> {
    match val {
        toml::Value::String(s) => Ok(toml_edit::Value::from(s.as_str())),
        toml::Value::Integer(i) => Ok(toml_edit::Value::from(*i)),
        toml::Value::Float(f) => Ok(toml_edit::Value::from(*f)),
        toml::Value::Boolean(b) => Ok(toml_edit::Value::from(*b)),
        toml::Value::Datetime(d) => d
            .to_string()
            .parse::<toml_edit::Value>()
            .map_err(|e| anyhow::anyhow!("TOML datetime error: {e}")),
        toml::Value::Array(arr) => {
            let mut out = toml_edit::Array::new();
            for item in arr {
                out.push(toml_value_to_edit_value(item)?);
            }
            Ok(toml_edit::Value::Array(out))
        }
        toml::Value::Table(tbl) => {
            let mut out = toml_edit::InlineTable::new();
            for (k, v) in tbl {
                out.insert(k, toml_value_to_edit_value(v)?);
            }
            Ok(toml_edit::Value::InlineTable(out))
        }
    }
}

fn write_with_backup(
    path: &Path,
    known_digest: Option<[u8; 32]>,
    old_text: Option<&str>,
    new_text: &str,
) -> Result<Option<PathBuf>> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let target = match std::fs::canonicalize(path) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(e) => bail!("Orrery can't find {}: {e}", path.display()),
    };

    let current = match std::fs::read_to_string(&target) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => bail!("Orrery can't read {}: {e}", target.display()),
    };
    if current.as_deref().map(|t| digest(t.as_bytes())) != known_digest {
        bail!("orrery.toml changed while upgrading. Run `orrery config upgrade` again.");
    }

    let backup_path = if let Some(old) = old_text {
        let mut bak = target.as_os_str().to_owned();
        bak.push(".bak");
        let bak = PathBuf::from(bak);
        let mut f = std::fs::File::create(&bak).with_context(|| format!("creating backup {}", bak.display()))?;
        f.write_all(old.as_bytes()).and_then(|()| f.sync_all())?;
        if let Ok(meta) = std::fs::metadata(&target) {
            let _ = std::fs::set_permissions(&bak, meta.permissions());
        }
        Some(bak)
    } else {
        None
    };

    let dir = target.parent().unwrap_or(Path::new("."));
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = dir.join(format!(".{name}.orrery-upgrade"));
    let result = (|| -> Result<()> {
        let mut file = std::fs::File::create(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
        file.write_all(new_text.as_bytes()).and_then(|()| file.sync_all())?;
        if let Ok(meta) = std::fs::metadata(&target) {
            std::fs::set_permissions(&tmp, meta.permissions())?;
        }
        std::fs::rename(&tmp, &target).with_context(|| format!("replacing {}", target.display()))?;
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result?;
    Ok(backup_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrades_moonraker_conf_with_backup_and_no_version() {
        let dir = tempfile::tempdir().unwrap();
        let moonraker = dir.path().join("moonraker.conf");
        let toml_path = dir.path().join("orrery.toml");
        std::fs::write(
            &moonraker,
            "[server]\nport: 7125\nssl_port: 7130\n[zeroconf]\nmdns_hostname: voron\n[power led]\ntype: gpio\n",
        )
        .unwrap();
        std::fs::write(
            &toml_path,
            "# User comment\n[server]\nhost = \"127.0.0.1\"\n\n[authorization.keys]\nadmin = [\"ha\"]\n",
        )
        .unwrap();

        // Dry run writes nothing.
        let dry = run(&toml_path, Some(&moonraker), true).unwrap();
        assert!(!dry.wrote);
        assert!(!dry.changes.is_empty());
        assert!(!dir.path().join("orrery.toml.bak").exists());

        // Real run writes backup and updates orrery.toml.
        let res = run(&toml_path, Some(&moonraker), false).unwrap();
        assert!(res.wrote);
        assert_eq!(res.backup_path.as_deref(), Some(dir.path().join("orrery.toml.bak").as_path()));
        assert!(dir.path().join("orrery.toml.bak").exists());

        let updated = std::fs::read_to_string(&toml_path).unwrap();
        assert!(updated.contains("# User comment"));
        assert!(!updated.contains("config_version"));
        let tbl: toml::Table = toml::from_str(&updated).unwrap();
        assert_eq!(tbl["server"]["host"].as_str(), Some("127.0.0.1"));
        assert_eq!(tbl["server"]["port"].as_integer(), Some(7125));
        assert!(tbl["server"].get("ssl_port").is_none());
        assert_eq!(tbl["avahi"]["mdns_hostname"].as_str(), Some("voron"));
        assert_eq!(tbl["authorization"]["keys"]["admin"][0].as_str(), Some("ha"));
        assert!(tbl.get("power led").is_none());

        // Second run has no changes.
        let second = run(&toml_path, Some(&moonraker), false).unwrap();
        assert!(!second.wrote);
        assert!(second.changes.is_empty());
    }

    #[test]
    fn no_moonraker_and_compat_disabled_skip_moonraker_conf() {
        let dir = tempfile::tempdir().unwrap();
        let moonraker = dir.path().join("moonraker.conf");
        let toml_path = dir.path().join("orrery.toml");
        std::fs::write(&moonraker, "[server]\nport: 7125\n").unwrap();
        std::fs::write(&toml_path, "[server]\nhost = \"127.0.0.1\"\n").unwrap();

        // --no-moonraker skips moonraker.conf.
        let res = run(&toml_path, None, false).unwrap();
        assert!(!res.wrote);
        assert!(res.changes.is_empty());

        // [moonraker_compat] enabled = false also skips moonraker.conf.
        std::fs::write(&toml_path, "[moonraker_compat]\nenabled = false\n").unwrap();
        let res = run(&toml_path, Some(&moonraker), false).unwrap();
        assert!(!res.wrote);
        assert!(res.changes.is_empty());
    }

    #[test]
    fn upgrade_respects_config_edits_false() {
        let dir = tempfile::tempdir().unwrap();
        let moonraker = dir.path().join("moonraker.conf");
        let toml_path = dir.path().join("orrery.toml");
        std::fs::write(&moonraker, "[server]\nport: 7125\n").unwrap();
        std::fs::write(&toml_path, "[server]\nconfig_edits = false\n").unwrap();

        // --dry-run works, real write refuses.
        let dry = run(&toml_path, Some(&moonraker), true).unwrap();
        assert!(!dry.changes.is_empty());
        let err = run(&toml_path, Some(&moonraker), false).unwrap_err().to_string();
        assert!(err.contains("config_edits is false"), "{err}");
    }
}
