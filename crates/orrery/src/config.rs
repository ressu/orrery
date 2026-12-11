//! orrery's config: `moonraker.conf`, read for convenience, and orrery's own `orrery.toml`.
//!
//! `moonraker.conf` follows Moonraker's rules (`confighelper.py`): `key: value` or
//! `key = value`, full-line and inline (` #`, ` ;`) comments, indented continuation lines, and
//! `[include <glob>]`.
//!
//! `orrery.toml` uses the same section and option names, as TOML tables. A table inside a table
//! is a named section: `[webcam.front]` is `[webcam front]` in `moonraker.conf`, and
//! `[agent.spoolman]` is the agent `spoolman`. Inside a named section, a further table is one
//! option with a table as its value, such as an agent's `maps`. When both files set an option,
//! `orrery.toml` wins.
//!
//! Components read options through [`Section`] getters with defaults. Every read is recorded, so
//! `server.config` can report the parsed values the way Moonraker does. `server.config`'s `orig`
//! stays Moonraker's: the text of `moonraker.conf`, so clients written for Moonraker find what
//! they expect.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

#[derive(Debug, Default)]
pub struct Config {
    /// Sections in file order, with options in file order. Option names are lowercase.
    sections: Vec<(String, Vec<(String, String)>)>,
    /// `orrery.toml`'s sections, with typed values.
    typed: Vec<(String, Vec<(String, Value)>)>,
    /// `orrery.toml`, when it was read.
    toml_file: Option<PathBuf>,
    /// Where `orrery.toml` is, or would be, and a SHA-256 of its text as read at startup:
    /// `None` when there was no file. Config edits check it ([`crate::config_edit`]).
    toml_source: Option<(PathBuf, Option<[u8; 32]>)>,
    /// Each file read, with the sections it defines.
    files: Vec<(PathBuf, Vec<String>)>,
    /// Values read by components, as `server.config` reports them under `config`.
    parsed: Mutex<Map<String, Value>>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let mut config = Config::default();
        let mut visited = BTreeSet::new();
        config.parse_file(path, &mut visited)?;
        Ok(config)
    }

    /// Reads `moonraker.conf` if it exists; a missing file gives an empty config.
    pub fn load_optional(path: &Path) -> Result<Self> {
        let mut config = Config::default();
        let mut visited = BTreeSet::new();
        match path.canonicalize() {
            Ok(_) => config.parse_file(path, &mut visited)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("can't open {}", path.display())),
        }
        Ok(config)
    }

    /// Reads `orrery.toml` over the `moonraker.conf` already loaded.
    pub fn load_toml(&mut self, path: &Path) -> Result<()> {
        let text = std::fs::read_to_string(path).with_context(|| format!("can't read {}", path.display()))?;
        self.parse_toml(&text, path)?;
        self.toml_source = Some((path.to_path_buf(), Some(crate::config_edit::digest(text.as_bytes()))));
        Ok(())
    }

    /// Where `orrery.toml` is when it wasn't there to read, so an edit can create it.
    pub fn set_missing_toml(&mut self, path: &Path) {
        self.toml_source = Some((path.to_path_buf(), None));
    }

    /// Where `orrery.toml` is, and the digest of what was read from it, if anything.
    pub fn toml_source(&self) -> Option<(&Path, Option<[u8; 32]>)> {
        self.toml_source.as_ref().map(|(p, d)| (p.as_path(), *d))
    }

    pub(crate) fn parse_toml(&mut self, text: &str, path: &Path) -> Result<()> {
        let table: toml::Table =
            toml::from_str(text).with_context(|| format!("{} isn't valid TOML", path.display()))?;
        let mut names = Vec::new();
        for (name, value) in table {
            let toml::Value::Table(options) = value else {
                bail!("{}: `{name}` must be inside a table, such as [server]", path.display());
            };
            let mut plain = Vec::new();
            for (key, value) in options {
                match value {
                    toml::Value::Table(named) => {
                        let section = format!("{name} {key}");
                        let named = named.into_iter().map(|(k, v)| (k.to_ascii_lowercase(), json_value(v))).collect();
                        self.typed.push((section.clone(), named));
                        names.push(section);
                    }
                    other => plain.push((key.to_ascii_lowercase(), json_value(other))),
                }
            }
            if !plain.is_empty() || !names.iter().any(|n| n.starts_with(&format!("{name} "))) {
                self.typed.push((name.clone(), plain));
                names.push(name);
            }
        }
        self.files.push((path.to_path_buf(), names));
        self.toml_file = Some(path.to_path_buf());
        Ok(())
    }

    #[cfg(test)]
    pub fn parse(text: &str) -> Result<Self> {
        let mut config = Config::default();
        config.parse_text(text, Path::new("moonraker.conf"), &mut BTreeSet::new())?;
        Ok(config)
    }

    fn parse_file(&mut self, path: &Path, visited: &mut BTreeSet<PathBuf>) -> Result<()> {
        let canonical = path.canonicalize().with_context(|| format!("can't open {}", path.display()))?;
        if !visited.insert(canonical.clone()) {
            bail!("{} includes itself", path.display());
        }
        let text = std::fs::read_to_string(&canonical).with_context(|| format!("can't read {}", path.display()))?;
        self.parse_text(&text, path, visited)
    }

    fn parse_text(&mut self, text: &str, path: &Path, visited: &mut BTreeSet<PathBuf>) -> Result<()> {
        let file_index = self.files.len();
        self.files.push((path.to_path_buf(), Vec::new()));
        let mut section: Option<usize> = None;
        let mut option_indent: Option<usize> = None;
        for (lineno, raw) in text.lines().enumerate() {
            let trimmed = raw.trim_start();
            if trimmed.is_empty() || trimmed.starts_with(['#', ';']) {
                continue;
            }
            let mut line = raw.replace('\t', "    ");
            if let Some(pos) = inline_comment(&line) {
                line.truncate(pos);
            }
            let line = line.replace(" \\#", " #").replace(" \\;", " ;");
            let indent = line.len() - line.trim_start().len();
            if let Some(oi) = option_indent
                && indent > oi
            {
                let (_, options) = &mut self.sections[section.expect("an option implies a section")];
                let value = &mut options.last_mut().expect("an indent implies an option").1;
                value.push('\n');
                value.push_str(line.trim());
                continue;
            }
            let content = line.trim();
            if let Some(name) = content.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                option_indent = None;
                let name = name.trim();
                if let Some(pattern) = name.strip_prefix("include ") {
                    self.include(pattern.trim(), path, visited)?;
                    section = None;
                    continue;
                }
                section = Some(match self.sections.iter().position(|(n, _)| n == name) {
                    Some(i) => i,
                    None => {
                        self.sections.push((name.to_owned(), Vec::new()));
                        self.sections.len() - 1
                    }
                });
                let file_sections = &mut self.files[file_index].1;
                if !file_sections.iter().any(|s| s == name) {
                    file_sections.push(name.to_owned());
                }
                continue;
            }
            let Some(sidx) = section else {
                bail!("{}:{}: option outside a section: {content}", path.display(), lineno + 1);
            };
            let Some(sep) = content.find([':', '=']) else {
                bail!("{}:{}: expected `option: value`, got {content:?}", path.display(), lineno + 1);
            };
            let key = content[..sep].trim().to_ascii_lowercase();
            let value = content[sep + 1..].trim().to_owned();
            let options = &mut self.sections[sidx].1;
            match options.iter_mut().find(|(k, _)| *k == key) {
                Some(existing) => existing.1 = value,
                None => options.push((key, value)),
            }
            option_indent = Some(indent);
        }
        Ok(())
    }

    fn include(&mut self, pattern: &str, from: &Path, visited: &mut BTreeSet<PathBuf>) -> Result<()> {
        let base =
            if pattern.starts_with('/') { PathBuf::new() } else { from.parent().unwrap_or(Path::new(".")).into() };
        let full = base.join(pattern);
        let dir = full.parent().unwrap_or(Path::new("."));
        let name_pattern = full.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
            .with_context(|| format!("[include {pattern}]: can't read {}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.file_name().is_some_and(|n| glob_match(&name_pattern, &n.to_string_lossy())))
            .collect();
        if paths.is_empty() {
            bail!("no files match [include {pattern}]");
        }
        paths.sort();
        for p in paths {
            self.parse_file(&p, visited)?;
        }
        Ok(())
    }

    pub fn section(&self, name: &str) -> Section<'_> {
        let options = self.sections.iter().find(|(n, _)| n == name).map(|(_, o)| o.as_slice()).unwrap_or(&[]);
        let typed = self.typed.iter().find(|(n, _)| n == name).map(|(_, o)| o.as_slice()).unwrap_or(&[]);
        let mut parsed = self.parsed.lock().expect("config lock");
        parsed.entry(name.to_owned()).or_insert_with(|| Value::Object(Map::new()));
        Section { config: self, name: name.to_owned(), options, typed }
    }

    /// A section's options as JSON, without recording them as read: `orrery.toml`'s values with
    /// their types, over `moonraker.conf`'s text. `None` if neither file has the section.
    pub fn section_json(&self, name: &str) -> Option<Map<String, Value>> {
        let ini = self.sections.iter().find(|(n, _)| n == name);
        let typed = self.typed.iter().find(|(n, _)| n == name);
        if ini.is_none() && typed.is_none() {
            return None;
        }
        let mut out = Map::new();
        for (k, v) in ini.map(|(_, o)| o.as_slice()).unwrap_or_default() {
            out.insert(k.clone(), json!(v));
        }
        for (k, v) in typed.map(|(_, o)| o.as_slice()).unwrap_or_default() {
            out.insert(k.clone(), v.clone());
        }
        Some(out)
    }

    /// The options `orrery.toml` sets in a section, in its order.
    pub fn toml_keys(&self, section: &str) -> Vec<String> {
        self.typed.iter().filter(|(n, _)| n == section).flat_map(|(_, o)| o.iter().map(|(k, _)| k.clone())).collect()
    }

    /// Whether `orrery.toml` sets an option, leaving `moonraker.conf` out.
    pub fn toml_has(&self, section: &str, key: &str) -> bool {
        self.typed.iter().any(|(n, o)| n == section && o.iter().any(|(k, _)| k == key))
    }

    /// The names of sections that start with `prefix`, such as every `[webcam <name>]`, from
    /// both files.
    pub fn section_names(&self, prefix: &str) -> Vec<String> {
        let mut names: Vec<String> =
            self.sections.iter().map(|(n, _)| n).filter(|n| n.starts_with(prefix)).cloned().collect();
        for (n, _) in &self.typed {
            if n.starts_with(prefix) && !names.contains(n) {
                names.push(n.clone());
            }
        }
        names
    }

    /// `server.config`'s `orig`: every section's raw options, after a `DEFAULT` entry.
    pub fn orig(&self) -> Value {
        let mut out = Map::new();
        out.insert("DEFAULT".into(), json!({}));
        for (name, options) in &self.sections {
            let opts: Map<String, Value> = options.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
            out.insert(name.clone(), Value::Object(opts));
        }
        Value::Object(out)
    }

    /// Reads the options Moonraker's components read and orrery doesn't, with Moonraker's
    /// defaults, so `server.config` lists them as Moonraker does: Fluidd and Mainsail show that
    /// list. It also lists every component's section in Moonraker's load order, so call it
    /// before orrery's components read their options.
    pub fn record_moonraker_options(&self) -> Result<()> {
        use Moonraker::*;
        for (name, options) in MOONRAKER_OPTIONS {
            let s = self.section(name);
            for (key, default) in *options {
                match default {
                    Int(d) => drop(s.get_int(key, *d)?),
                    OptInt => match s.get_value(key) {
                        Some(_) => drop(s.get_int(key, 0)?),
                        None => s.record(key, Value::Null),
                    },
                    Float(d) => drop(s.get_float(key, *d)?),
                    Bool(d) => drop(s.get_bool(key, *d)?),
                    Str(d) => drop(s.get_str(key, d)),
                    OptStr => drop(s.get_opt_str(key)),
                    List => drop(s.get_list(key)),
                }
            }
        }
        Ok(())
    }

    pub fn parsed(&self) -> Value {
        Value::Object(self.parsed.lock().expect("config lock").clone())
    }

    /// `server.config`'s `files`: each file's name relative to the main file's folder.
    /// Whether a `moonraker.conf` was read, besides `orrery.toml`.
    pub fn read_moonraker_conf(&self) -> bool {
        self.files.iter().any(|(path, _)| Some(path) != self.toml_file.as_ref())
    }

    pub fn files(&self) -> Value {
        let base = self.files.first().and_then(|(p, _)| p.parent()).map(Path::to_path_buf).unwrap_or_default();
        let list: Vec<Value> = self
            .files
            .iter()
            .map(|(path, sections)| {
                let name = path.strip_prefix(&base).unwrap_or(path).display().to_string();
                json!({"filename": name, "sections": sections})
            })
            .collect();
        Value::Array(list)
    }

    /// Produces a merged TOML table of Orrery's configuration: supported options from
    /// `moonraker.conf` (converted to `orrery.toml`'s layout and types), overlaid by
    /// `orrery.toml`'s own options. Unknown `moonraker.conf` sections and options are excluded.
    pub fn merged_toml(&self) -> Result<toml::Table> {
        let mut root = toml::Table::new();
        for (section, options) in &self.sections {
            convert_moonraker_section(&mut root, section, options)?;
        }
        for (section, options) in &self.typed {
            overlay_toml_section(&mut root, section, options)?;
        }
        Ok(root)
    }

    /// Returns the merged configuration as a sanitized TOML string for debug logging.
    /// Removes `[authorization.keys]` and `[machine] sudo_password`, and redacts other
    /// sensitive string fields.
    pub fn sanitized_toml_string(&self) -> Result<String> {
        let mut table = self.merged_toml()?;
        if let Some(toml::Value::Table(auth)) = table.get_mut("authorization") {
            auth.remove("keys");
            if auth.is_empty() {
                table.remove("authorization");
            }
        }
        if let Some(toml::Value::Table(machine)) = table.get_mut("machine") {
            machine.remove("sudo_password");
            if machine.is_empty() {
                table.remove("machine");
            }
        }
        redact_sensitive_fields(&mut table);
        crate::config_upgrade::table_to_toml_string(&table)
    }
}

/// A TOML value as JSON. Dates and times become their TOML text.
fn json_value(v: toml::Value) -> Value {
    match v {
        toml::Value::String(s) => Value::String(s),
        toml::Value::Integer(i) => json!(i),
        toml::Value::Float(f) => json!(f),
        toml::Value::Boolean(b) => json!(b),
        toml::Value::Datetime(d) => json!(d.to_string()),
        toml::Value::Array(a) => Value::Array(a.into_iter().map(json_value).collect()),
        toml::Value::Table(t) => Value::Object(t.into_iter().map(|(k, v)| (k, json_value(v))).collect()),
    }
}

/// Finds an inline comment: a `#` or `;` preceded by at least one space.
fn inline_comment(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    (1..bytes.len()).find(|&i| matches!(bytes[i], b'#' | b';') && bytes[i - 1] == b' ').map(|i| {
        let mut start = i;
        while start > 0 && bytes[start - 1] == b' ' {
            start -= 1;
        }
        start
    })
}

/// Shell-style `*` and `?` matching, enough for `[include]` file names.
fn glob_match(pattern: &str, name: &str) -> bool {
    fn go(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => go(&p[1..], n) || (!n.is_empty() && go(p, &n[1..])),
            (Some(b'?'), Some(_)) => go(&p[1..], &n[1..]),
            (Some(a), Some(b)) if a == b => go(&p[1..], &n[1..]),
            _ => false,
        }
    }
    go(pattern.as_bytes(), name.as_bytes())
}

/// One section's options. Each getter records the value it returns in `server.config`.
pub struct Section<'c> {
    config: &'c Config,
    name: String,
    options: &'c [(String, String)],
    /// The same section in `orrery.toml`, which wins over `moonraker.conf`.
    typed: &'c [(String, Value)],
}

impl Section<'_> {
    fn raw(&self, key: &str) -> Option<&str> {
        self.options.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    fn typed(&self, key: &str) -> Option<&Value> {
        self.typed.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn typed_error(&self, key: &str, what: &str, got: &Value) -> anyhow::Error {
        let file = self.config.toml_file.as_deref().unwrap_or(Path::new("orrery.toml"));
        anyhow::anyhow!("{}: [{}] {key}: {what}, got {got}", file.display(), self.name)
    }

    /// Whether the option is set, in either file. Unlike the getters, it doesn't list the
    /// option in `server.config`: for orrery's own options, which Moonraker doesn't have.
    pub fn has(&self, key: &str) -> bool {
        self.typed(key).is_some() || self.raw(key).is_some()
    }

    /// An option's value as JSON: from `orrery.toml` as it's typed there, or the text from
    /// `moonraker.conf`. For options that hold a table or a list, such as an agent's `maps`.
    pub fn get_value(&self, key: &str) -> Option<Value> {
        let v = self.typed(key).cloned().or_else(|| self.raw(key).map(|s| json!(s)));
        self.record(key, v.clone().unwrap_or_default());
        v
    }

    fn record(&self, key: &str, value: Value) {
        let mut parsed = self.config.parsed.lock().expect("config lock");
        if let Some(Value::Object(section)) = parsed.get_mut(&self.name) {
            section.insert(key.to_owned(), value);
        }
    }

    fn error(&self, key: &str, what: &str) -> anyhow::Error {
        anyhow::anyhow!("[{}] {key}: {what}, got {:?}", self.name, self.raw(key).unwrap_or_default())
    }

    /// A string. From `orrery.toml`, a number or a boolean is taken as its text.
    pub fn get_str(&self, key: &str, default: &str) -> String {
        let v = self.get_opt_str_unrecorded(key).unwrap_or_else(|| default.to_owned());
        self.record(key, json!(v));
        v
    }

    pub fn get_opt_str(&self, key: &str) -> Option<String> {
        let v = self.get_opt_str_unrecorded(key);
        self.record(key, json!(v));
        v
    }

    fn get_opt_str_unrecorded(&self, key: &str) -> Option<String> {
        match self.typed(key) {
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => Some(other.to_string()),
            None => self.raw(key).map(str::to_owned),
        }
    }

    /// A list: a TOML array, or one item per line, as Moonraker's `getlist`. Blank lines are
    /// skipped.
    pub fn get_list(&self, key: &str) -> Vec<String> {
        let v: Vec<String> = match self.typed(key) {
            Some(Value::Array(items)) => {
                items.iter().map(|i| i.as_str().map_or_else(|| i.to_string(), str::to_owned)).collect()
            }
            Some(Value::String(s)) => lines(s),
            Some(other) => vec![other.to_string()],
            None => lines(self.raw(key).unwrap_or_default()),
        };
        self.record(key, json!(v));
        v
    }

    pub fn get_int(&self, key: &str, default: i64) -> Result<i64> {
        let v = match (self.typed(key), self.raw(key)) {
            (Some(t), _) => t.as_i64().ok_or_else(|| self.typed_error(key, "expected a whole number", t))?,
            (None, Some(s)) => s.parse().map_err(|_| self.error(key, "expected a whole number"))?,
            (None, None) => default,
        };
        self.record(key, json!(v));
        Ok(v)
    }

    pub fn get_float(&self, key: &str, default: f64) -> Result<f64> {
        let v = match (self.typed(key), self.raw(key)) {
            (Some(t), _) => t.as_f64().ok_or_else(|| self.typed_error(key, "expected a number", t))?,
            (None, Some(s)) => s.parse().map_err(|_| self.error(key, "expected a number"))?,
            (None, None) => default,
        };
        self.record(key, json!(v));
        Ok(v)
    }

    pub fn get_bool(&self, key: &str, default: bool) -> Result<bool> {
        let v = match (self.typed(key), self.raw(key).map(str::to_ascii_lowercase).as_deref()) {
            (Some(t), _) => t.as_bool().ok_or_else(|| self.typed_error(key, "expected true or false", t))?,
            (None, Some("true" | "yes" | "on" | "1")) => true,
            (None, Some("false" | "no" | "off" | "0")) => false,
            (None, Some(_)) => return Err(self.error(key, "expected true or false")),
            (None, None) => default,
        };
        self.record(key, json!(v));
        Ok(v)
    }

    pub fn get_duration(&self, key: &str, default: std::time::Duration) -> Result<std::time::Duration> {
        let v = match (self.typed(key), self.raw(key)) {
            (Some(t), _) => orrery_proto::duration::parse_duration(key, t).map_err(|e| {
                let file = self.config.toml_file.as_deref().unwrap_or(Path::new("orrery.toml"));
                anyhow::anyhow!("{}: [{}] {e}", file.display(), self.name)
            })?,
            (None, Some(s)) => orrery_proto::duration::parse_duration_str(s).map_err(|e| self.error(key, &e))?,
            (None, None) => default,
        };
        self.record(key, json!(orrery_proto::duration::format_duration(v)));
        Ok(v)
    }
}

fn lines(s: &str) -> Vec<String> {
    s.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect()
}

/// The default of an option in [`MOONRAKER_OPTIONS`].
enum Moonraker {
    Int(i64),
    /// A whole number, or `null` when it isn't set.
    OptInt,
    Float(f64),
    Bool(bool),
    Str(&'static str),
    /// A string, or `null` when it isn't set.
    OptStr,
    List,
}

/// Moonraker's components, in the order it loads them, and the options each reads that orrery
/// doesn't. Options orrery reads itself are recorded when it reads them.
const MOONRAKER_OPTIONS: &[(&str, &[(&str, Moonraker)])] = &[
    (
        "server",
        &[
            ("ssl_port", Moonraker::Int(7130)),
            ("enable_debug_logging", Moonraker::Bool(false)),
            ("use_xheaders", Moonraker::Bool(true)),
            ("ssl_certificate_path", Moonraker::OptStr),
            ("ssl_key_path", Moonraker::OptStr),
            ("route_prefix", Moonraker::OptStr),
            ("max_websocket_connections", Moonraker::Int(50)),
        ],
    ),
    ("template", &[]),
    ("secrets", &[("secrets_path", Moonraker::OptStr)]),
    ("database", &[]),
    ("dbus_manager", &[]),
    (
        "file_manager",
        &[
            ("enable_object_processing", Moonraker::Bool(false)),
            ("default_metadata_parser_timeout", Moonraker::Float(20.0)),
            ("enable_observer_warnings", Moonraker::Bool(true)),
            ("enable_inotify_warnings", Moonraker::Bool(true)),
            ("config_path", Moonraker::OptStr),
            ("log_path", Moonraker::OptStr),
        ],
    ),
    (
        "authorization",
        &[
            ("login_timeout", Moonraker::Int(90)),
            ("force_logins", Moonraker::Bool(false)),
            ("default_source", Moonraker::Str("moonraker")),
            ("enable_api_key", Moonraker::Bool(true)),
            ("max_login_attempts", Moonraker::OptInt),
        ],
    ),
    ("klippy_apis", &[]),
    (
        "machine",
        &[
            ("sudo_password", Moonraker::OptStr),
            ("shutdown_action", Moonraker::Str("poweroff")),
            ("force_validation", Moonraker::Bool(false)),
            ("validate_service", Moonraker::Bool(true)),
            ("validate_config", Moonraker::Bool(true)),
        ],
    ),
    ("shell_command", &[]),
    ("data_store", &[]),
    ("proc_stats", &[]),
    ("job_state", &[]),
    ("job_queue", &[]),
    ("history", &[]),
    ("http_client", &[]),
    (
        "announcements",
        &[
            ("enable_moonlight", Moonraker::Bool(true)),
            ("dev_mode", Moonraker::Bool(false)),
            ("subscriptions", Moonraker::List),
        ],
    ),
    ("webcam", &[]),
    ("extensions", &[]),
];

/// Where `moonraker.conf` is: `[moonraker_compat] moonraker_conf` in `orrery.toml`, or else
/// `moonraker.conf` in `orrery.toml`'s folder. A relative path is relative to `orrery.toml`'s
/// folder, and `~` is `home`, the printer's user's home. An `orrery.toml` that doesn't parse
/// gives the usual path: reading it later says what's wrong.
pub fn moonraker_conf_path(toml_path: &Path, home: &Path) -> Result<PathBuf> {
    let folder = toml_path.parent().unwrap_or(Path::new("/"));
    let usual = folder.join("moonraker.conf");
    let Ok(text) = std::fs::read_to_string(toml_path) else { return Ok(usual) };
    let Ok(table) = toml::from_str::<toml::Table>(&text) else { return Ok(usual) };
    let Some(value) = table.get("moonraker_compat").and_then(|t| t.get("moonraker_conf")) else { return Ok(usual) };
    let Some(path) = value.as_str().filter(|p| !p.trim().is_empty()) else {
        bail!("{}: [moonraker_compat] moonraker_conf: {} isn't a path", toml_path.display(), json_value(value.clone()));
    };
    let path = Path::new(path);
    Ok(match path.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => folder.join(path),
    })
}

#[derive(Clone, Copy)]
enum MoonrakerOptKind {
    Str,
    Int,
    Float,
    Bool,
    List,
    UpdaterList,
    Pairs,
}

const SERVER_OPTS: &[(&str, MoonrakerOptKind)] = &[
    ("host", MoonrakerOptKind::Str),
    ("port", MoonrakerOptKind::Int),
    ("klippy_uds_address", MoonrakerOptKind::Str),
    ("max_upload_size", MoonrakerOptKind::Int),
    ("use_xheaders", MoonrakerOptKind::Bool),
];

const FILE_MANAGER_OPTS: &[(&str, MoonrakerOptKind)] = &[
    ("enable_config_write_access", MoonrakerOptKind::Bool),
    ("queue_gcode_uploads", MoonrakerOptKind::Bool),
    ("file_system_observer", MoonrakerOptKind::Str),
    ("enable_observer_warnings", MoonrakerOptKind::Bool),
];

const JOB_QUEUE_OPTS: &[(&str, MoonrakerOptKind)] = &[
    ("load_on_startup", MoonrakerOptKind::Bool),
    ("automatic_transition", MoonrakerOptKind::Bool),
    ("job_transition_delay", MoonrakerOptKind::Float),
    ("job_transition_gcode", MoonrakerOptKind::Str),
];

const MACHINE_OPTS: &[(&str, MoonrakerOptKind)] =
    &[("provider", MoonrakerOptKind::Str), ("shutdown_action", MoonrakerOptKind::Str)];

const DATA_STORE_OPTS: &[(&str, MoonrakerOptKind)] =
    &[("temperature_store_size", MoonrakerOptKind::Int), ("gcode_store_size", MoonrakerOptKind::Int)];

const DATABASE_OPTS: &[(&str, MoonrakerOptKind)] = &[("database_path", MoonrakerOptKind::Str)];

const AUTHORIZATION_OPTS: &[(&str, MoonrakerOptKind)] = &[
    ("force_logins", MoonrakerOptKind::Bool),
    ("login_timeout", MoonrakerOptKind::Int),
    ("max_login_attempts", MoonrakerOptKind::Int),
    ("trusted_proxies", MoonrakerOptKind::List),
    ("cors_domains", MoonrakerOptKind::List),
    ("trusted_clients", MoonrakerOptKind::List),
];

const SPOOLMAN_OPTS: &[(&str, MoonrakerOptKind)] =
    &[("server", MoonrakerOptKind::Str), ("sync_rate", MoonrakerOptKind::Int)];

const WEBCAM_OPTS: &[(&str, MoonrakerOptKind)] = &[
    ("stream_url", MoonrakerOptKind::Str),
    ("snapshot_url", MoonrakerOptKind::Str),
    ("service", MoonrakerOptKind::Str),
    ("enabled", MoonrakerOptKind::Bool),
    ("location", MoonrakerOptKind::Str),
    ("icon", MoonrakerOptKind::Str),
    ("aspect_ratio", MoonrakerOptKind::Str),
    ("target_fps", MoonrakerOptKind::Int),
    ("target_fps_idle", MoonrakerOptKind::Int),
    ("flip_horizontal", MoonrakerOptKind::Bool),
    ("flip_vertical", MoonrakerOptKind::Bool),
    ("rotation", MoonrakerOptKind::Int),
];

const UPDATE_MANAGER_GLOBAL_OPTS: &[(&str, MoonrakerOptKind)] = &[
    ("refresh_interval", MoonrakerOptKind::Int),
    ("enable_auto_refresh", MoonrakerOptKind::Bool),
    ("refresh_window", MoonrakerOptKind::Str),
    ("channel", MoonrakerOptKind::Str),
    ("enable_system_updates", MoonrakerOptKind::Bool),
];

const UPDATE_MANAGER_KLIPPER_OPTS: &[(&str, MoonrakerOptKind)] = &[
    ("channel", MoonrakerOptKind::Str),
    ("pinned_commit", MoonrakerOptKind::Str),
    ("refresh_interval", MoonrakerOptKind::Int),
    ("report_anomalies", MoonrakerOptKind::Bool),
    ("enabled", MoonrakerOptKind::Bool),
];

const UPDATE_MANAGER_ENTRY_OPTS: &[(&str, MoonrakerOptKind)] = &[
    ("type", MoonrakerOptKind::Str),
    ("path", MoonrakerOptKind::Str),
    ("origin", MoonrakerOptKind::Str),
    ("moved_origin", MoonrakerOptKind::Str),
    ("primary_branch", MoonrakerOptKind::Str),
    ("pinned_commit", MoonrakerOptKind::Str),
    ("virtualenv", MoonrakerOptKind::Str),
    ("env", MoonrakerOptKind::Str),
    ("pip_environment_variables", MoonrakerOptKind::Pairs),
    ("requirements", MoonrakerOptKind::Str),
    ("system_dependencies", MoonrakerOptKind::Str),
    ("install_script", MoonrakerOptKind::Str),
    ("repo", MoonrakerOptKind::Str),
    ("channel", MoonrakerOptKind::Str),
    ("refresh_interval", MoonrakerOptKind::Int),
    ("managed_services", MoonrakerOptKind::UpdaterList),
    ("is_system_service", MoonrakerOptKind::Bool),
    ("info_tags", MoonrakerOptKind::UpdaterList),
    ("report_anomalies", MoonrakerOptKind::Bool),
];

pub(crate) fn parse_moonraker_bool(section: &str, key: &str, raw: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" => Ok(false),
        _ => bail!("[{section}] {key}: expected true or false, got {raw:?}"),
    }
}

fn parse_moonraker_opt(section: &str, key: &str, raw: &str, kind: MoonrakerOptKind) -> Result<toml::Value> {
    match kind {
        MoonrakerOptKind::Str => Ok(toml::Value::String(raw.to_owned())),
        MoonrakerOptKind::Int => {
            let v: i64 = raw.trim().parse().with_context(|| format!("[{section}] {key}: expected a whole number"))?;
            Ok(toml::Value::Integer(v))
        }
        MoonrakerOptKind::Float => {
            let v: f64 = raw.trim().parse().with_context(|| format!("[{section}] {key}: expected a number"))?;
            Ok(toml::Value::Float(v))
        }
        MoonrakerOptKind::Bool => Ok(toml::Value::Boolean(parse_moonraker_bool(section, key, raw)?)),
        MoonrakerOptKind::List => Ok(toml::Value::Array(lines(raw).into_iter().map(toml::Value::String).collect())),
        MoonrakerOptKind::UpdaterList => Ok(toml::Value::Array(
            raw.split(|c: char| c.is_whitespace() || c == ',')
                .filter(|w| !w.is_empty())
                .map(|w| toml::Value::String(w.to_owned()))
                .collect(),
        )),
        MoonrakerOptKind::Pairs => {
            let mut tbl = toml::Table::new();
            for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
                let (k, v) = line
                    .split_once('=')
                    .with_context(|| format!("[{section}] {key}: expected KEY=value, got {line:?}"))?;
                tbl.insert(k.trim().to_owned(), toml::Value::String(v.trim().to_owned()));
            }
            Ok(toml::Value::Table(tbl))
        }
    }
}

fn ensure_table<'a>(root: &'a mut toml::Table, name: &str) -> &'a mut toml::Table {
    if !matches!(root.get(name), Some(toml::Value::Table(_))) {
        root.insert(name.to_owned(), toml::Value::Table(toml::Table::new()));
    }
    match root.get_mut(name) {
        Some(toml::Value::Table(t)) => t,
        _ => unreachable!(),
    }
}

fn ensure_subtable<'a>(root: &'a mut toml::Table, parent: &str, child: &str) -> &'a mut toml::Table {
    let p = ensure_table(root, parent);
    ensure_table(p, child)
}

fn copy_supported_options(
    target: &mut toml::Table,
    section: &str,
    options: &[(String, String)],
    spec: &[(&str, MoonrakerOptKind)],
) -> Result<()> {
    for (key, raw) in options {
        if let Some((_, kind)) = spec.iter().find(|(k, _)| *k == key) {
            let val = parse_moonraker_opt(section, key, raw, *kind)?;
            target.insert(key.clone(), val);
        }
    }
    Ok(())
}

fn convert_moonraker_section(root: &mut toml::Table, section: &str, options: &[(String, String)]) -> Result<()> {
    match section {
        "server" => {
            let t = ensure_table(root, "server");
            copy_supported_options(t, section, options, SERVER_OPTS)?;
        }
        "file_manager" => {
            let t = ensure_table(root, "file_manager");
            copy_supported_options(t, section, options, FILE_MANAGER_OPTS)?;
        }
        "job_queue" => {
            let t = ensure_table(root, "job_queue");
            copy_supported_options(t, section, options, JOB_QUEUE_OPTS)?;
        }
        "machine" => {
            let t = ensure_table(root, "machine");
            copy_supported_options(t, section, options, MACHINE_OPTS)?;
        }
        "data_store" => {
            let t = ensure_table(root, "data_store");
            copy_supported_options(t, section, options, DATA_STORE_OPTS)?;
        }
        "database" => {
            let t = ensure_table(root, "database");
            copy_supported_options(t, section, options, DATABASE_OPTS)?;
        }
        "authorization" => {
            let t = ensure_table(root, "authorization");
            copy_supported_options(t, section, options, AUTHORIZATION_OPTS)?;
            if let Some((_, raw)) = options.iter().find(|(k, _)| k == "enable_api_key") {
                let enabled = parse_moonraker_bool(section, "enable_api_key", raw)?;
                let compat = ensure_table(root, "moonraker_compat");
                let role = if enabled { toml::Value::String("admin".into()) } else { toml::Value::Boolean(false) };
                compat.insert("legacy_key_role".into(), role);
            }
        }
        "zeroconf" => {
            let avahi = ensure_table(root, "avahi");
            if let Some((_, raw)) = options.iter().find(|(k, _)| k == "mdns_hostname") {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    avahi.insert("mdns_hostname".into(), toml::Value::String(trimmed.to_owned()));
                }
            }
        }
        "spoolman" => {
            let t = ensure_table(root, "spoolman");
            copy_supported_options(t, section, options, SPOOLMAN_OPTS)?;
        }
        "update_manager" => {
            let t = ensure_table(root, "update_manager");
            copy_supported_options(t, section, options, UPDATE_MANAGER_GLOBAL_OPTS)?;
        }
        "octoprint_compat" => {
            ensure_table(root, "octoprint_compat");
        }
        "analysis" => {
            let analysis = crate::presets::parse_analysis_options(section, options)?;
            let presets_tbl = ensure_table(root, "presets");
            presets_tbl.insert("klipper_estimator".into(), toml::Value::Boolean(true));

            let proc_tbl = ensure_subtable(root, "processor", "klipper_estimator");
            let extra_args = analysis.command_args();
            if !extra_args.is_empty() {
                let cmd: Vec<toml::Value> = analysis.command().into_iter().map(toml::Value::String).collect();
                proc_tbl.insert("command".into(), toml::Value::Array(cmd));
            }
            proc_tbl.insert("timeout".into(), toml::Value::Float(analysis.timeout));
            proc_tbl.insert(
                "postprocess".into(),
                toml::Value::String(if analysis.auto_analysis { "upload" } else { "manual" }.into()),
            );

            if analysis.estimator_updates.is_some() || analysis.platform_asset.is_some() {
                let um_tbl = ensure_subtable(root, "update_manager", "klipper_estimator");
                if let Some(enabled) = analysis.estimator_updates {
                    um_tbl.insert("enabled".into(), toml::Value::Boolean(enabled));
                }
                if let Some(asset) = analysis.platform_asset {
                    um_tbl.insert("asset".into(), toml::Value::String(asset));
                }
            }
        }
        s if s.starts_with("webcam ") => {
            let name = &s["webcam ".len()..];
            let t = ensure_subtable(root, "webcam", name);
            copy_supported_options(t, section, options, WEBCAM_OPTS)?;
        }
        s if s.starts_with("update_manager ") => {
            let name = &s["update_manager ".len()..];
            if name.eq_ignore_ascii_case("klipper") || name.eq_ignore_ascii_case("kalico") {
                let t = ensure_subtable(root, "update_manager", name);
                copy_supported_options(t, section, options, UPDATE_MANAGER_KLIPPER_OPTS)?;
            } else if name.eq_ignore_ascii_case("orrery") {
                let t = ensure_subtable(root, "update_manager", name);
                if let Some((_, raw)) = options.iter().find(|(k, _)| k == "enabled") {
                    let b = parse_moonraker_bool(section, "enabled", raw)?;
                    t.insert("enabled".into(), toml::Value::Boolean(b));
                }
            } else {
                let entry_type = options.iter().find(|(k, _)| k == "type").map(|(_, v)| v.trim().to_ascii_lowercase());
                if matches!(entry_type.as_deref(), Some("archive" | "web" | "zip" | "python")) {
                    return Ok(());
                }
                let t = ensure_subtable(root, "update_manager", name);
                copy_supported_options(t, section, options, UPDATE_MANAGER_ENTRY_OPTS)?;
            }
        }
        s if s.starts_with("button ") => {
            let name = s["button ".len()..].to_lowercase();
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                return Ok(());
            }
            let mut btn = toml::Table::new();
            let mut actions_to_add: Vec<(String, toml::Table)> = Vec::new();
            for (key, raw) in options {
                match key.as_str() {
                    "pin" => {
                        btn.insert("pin".into(), toml::Value::String(raw.clone()));
                    }
                    "debounce_period" | "minimum_event_time" => {
                        let v: f64 = raw
                            .trim()
                            .parse()
                            .with_context(|| format!("[{section}] {key}: expected a number of seconds"))?;
                        btn.insert(key.clone(), toml::Value::Float(v));
                    }
                    "on_press" | "on_release" => {
                        if let Some(converted) = crate::buttons::convert(&name, key, raw) {
                            match converted {
                                crate::buttons::Converted::BuiltIn(action_name) => {
                                    btn.insert(
                                        key.clone(),
                                        toml::Value::Array(vec![toml::Value::String(action_name.to_owned())]),
                                    );
                                }
                                crate::buttons::Converted::Action(action) => {
                                    btn.insert(
                                        key.clone(),
                                        toml::Value::Array(vec![toml::Value::String(action.name.clone())]),
                                    );
                                    if let crate::actions::Step::Method { method, params } = action.step {
                                        let mut act = toml::Table::new();
                                        act.insert("method".into(), toml::Value::String(method));
                                        if !params.is_empty() {
                                            let params_val = toml_value_from_json(&Value::Object(params))?;
                                            act.insert("params".into(), params_val);
                                        }
                                        actions_to_add.push((action.name, act));
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if !btn.is_empty() {
                let target = ensure_subtable(root, "button", &name);
                for (k, v) in btn {
                    target.insert(k, v);
                }
                for (aname, act) in actions_to_add {
                    let target_act = ensure_subtable(root, "action", &aname);
                    for (k, v) in act {
                        target_act.insert(k, v);
                    }
                }
            }
        }
        // Unknown Moonraker sections are not included.
        _ => {}
    }
    Ok(())
}

fn overlay_toml_section(root: &mut toml::Table, section: &str, options: &[(String, Value)]) -> Result<()> {
    if section == "zeroconf" {
        let avahi = ensure_table(root, "avahi");
        for (key, val) in options {
            if key == "mdns_hostname" && !avahi.contains_key("mdns_hostname") {
                avahi.insert(key.clone(), toml_value_from_json(val)?);
            }
        }
        return Ok(());
    }

    if section == "authorization" {
        let mut api_key_upgrade: Option<toml::Value> = None;
        {
            let target = ensure_table(root, "authorization");
            for (key, val) in options {
                if key == "enable_api_key" {
                    if let Some(b) = val.as_bool() {
                        api_key_upgrade =
                            Some(if b { toml::Value::String("admin".into()) } else { toml::Value::Boolean(false) });
                    }
                    continue;
                }
                target.insert(key.clone(), toml_value_from_json(val)?);
            }
        }
        if let Some(role) = api_key_upgrade {
            let compat = ensure_table(root, "moonraker_compat");
            compat.entry("legacy_key_role").or_insert(role);
        }
        return Ok(());
    }

    let target = if let Some((parent, child)) = section.split_once(' ') {
        ensure_subtable(root, parent, child)
    } else {
        ensure_table(root, section)
    };
    for (key, val) in options {
        target.insert(key.clone(), toml_value_from_json(val)?);
    }
    Ok(())
}

fn toml_value_from_json(v: &Value) -> Result<toml::Value> {
    match v {
        Value::Null => bail!("null values cannot be represented in TOML"),
        Value::Bool(b) => Ok(toml::Value::Boolean(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(toml::Value::Integer(i))
            } else if let Some(u) = n.as_u64() {
                Ok(toml::Value::Integer(i64::try_from(u).context("integer out of TOML range")?))
            } else if let Some(f) = n.as_f64() {
                Ok(toml::Value::Float(f))
            } else {
                bail!("unsupported number {n}")
            }
        }
        Value::String(s) => Ok(toml::Value::String(s.clone())),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(toml_value_from_json(item)?);
            }
            Ok(toml::Value::Array(out))
        }
        Value::Object(map) => {
            let mut tbl = toml::Table::new();
            for (k, val) in map {
                tbl.insert(k.clone(), toml_value_from_json(val)?);
            }
            Ok(toml::Value::Table(tbl))
        }
    }
}

fn redact_sensitive_fields(table: &mut toml::Table) {
    for (key, value) in table.iter_mut() {
        match value {
            toml::Value::Table(sub) => redact_sensitive_fields(sub),
            toml::Value::String(s) if is_sensitive_key(key) => {
                *s = "[REDACTED]".to_owned();
            }
            _ => {}
        }
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    matches!(k.as_str(), "password" | "sudo_password" | "secret" | "token" | "api_key")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moonraker_conf_is_found_from_orrery_toml() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("printer_data");
        let toml = data.join("config/orrery.toml");
        let home = Path::new("/home/printer");
        // No orrery.toml, or one without the option: moonraker.conf next to orrery.toml.
        assert_eq!(moonraker_conf_path(&toml, home).unwrap(), data.join("config/moonraker.conf"));
        let custom_toml = dir.path().join("custom/my-orrery.toml");
        assert_eq!(moonraker_conf_path(&custom_toml, home).unwrap(), dir.path().join("custom/moonraker.conf"));
        std::fs::create_dir_all(toml.parent().unwrap()).unwrap();
        let with = |text: &str| {
            std::fs::write(&toml, text).unwrap();
            moonraker_conf_path(&toml, home)
        };
        assert_eq!(with("[server]\nport = 7125\n").unwrap(), data.join("config/moonraker.conf"));
        // Relative to orrery.toml's folder, ~ is the printer's user's home, and absolute is as written.
        let set = |p: &str| with(&format!("[moonraker_compat]\nmoonraker_conf = \"{p}\"\n"));
        assert_eq!(set("old/moonraker.conf").unwrap(), data.join("config/old/moonraker.conf"));
        assert_eq!(set("~/klipper_config/moonraker.conf").unwrap(), home.join("klipper_config/moonraker.conf"));
        assert_eq!(set("/etc/moonraker.conf").unwrap(), PathBuf::from("/etc/moonraker.conf"));
        // Not a path: an error. Not TOML: the usual place, and reading it says what's wrong.
        assert!(with("[moonraker_compat]\nmoonraker_conf = 3\n").is_err());
        assert_eq!(with("[moonraker_compat\n").unwrap(), data.join("config/moonraker.conf"));
    }

    #[test]
    fn options_comments_and_multiline() {
        let c = Config::parse(
            "# comment\n[server]\nhost: 0.0.0.0  # inline\nPort = 7125\n\n[authorization]\ntrusted_clients:\n  10.0.0.0/8\n  127.0.0.1\n",
        )
        .unwrap();
        let s = c.section("server");
        assert_eq!(s.get_str("host", ""), "0.0.0.0");
        assert_eq!(s.get_int("port", 0).unwrap(), 7125);
        assert_eq!(c.orig()["authorization"]["trusted_clients"], json!("\n10.0.0.0/8\n127.0.0.1"));
        assert_eq!(c.parsed()["server"]["port"], json!(7125));
        assert_eq!(c.orig()["server"]["host"], json!("0.0.0.0"));
    }

    #[test]
    fn missing_section_gives_defaults() {
        let c = Config::parse("[server]\n").unwrap();
        assert!(!c.section("history").get_bool("x", false).unwrap());
        assert_eq!(c.parsed()["history"]["x"], json!(false));
    }

    #[test]
    fn toml_wins_and_keeps_types() {
        let mut c =
            Config::parse("[server]\nhost: 0.0.0.0\nport: 7125\n[webcam front]\nservice: mjpegstreamer\n").unwrap();
        c.parse_toml(
            r#"
[server]
port = 7126

[file_manager]
queue_gcode_uploads = true

[webcam.front]
service = "webrtc-camerastreamer"

[webcam.back]
location = "door"

[agent.spoolman]
command = "~/orrery/agents/orrery-spoolman"
history_fields = ["spool_ids"]

[agent.spoolman.maps]
"server.spoolman" = "agent.spoolman"
"#,
            Path::new("orrery.toml"),
        )
        .unwrap();
        let server = c.section("server");
        assert_eq!(server.get_int("port", 0).unwrap(), 7126);
        assert_eq!(server.get_str("host", ""), "0.0.0.0");
        drop(server);
        assert!(c.section("file_manager").get_bool("queue_gcode_uploads", false).unwrap());
        assert_eq!(c.section("webcam front").get_str("service", ""), "webrtc-camerastreamer");
        assert_eq!(c.section_names("webcam "), vec!["webcam front", "webcam back"]);
        let agent = c.section("agent spoolman");
        assert_eq!(agent.get_list("history_fields"), vec!["spool_ids"]);
        assert_eq!(agent.get_value("maps"), Some(json!({"server.spoolman": "agent.spoolman"})));
        drop(agent);
        // `orig` stays moonraker.conf's text; the parsed values are the ones in effect.
        assert_eq!(c.orig()["server"]["port"], json!("7125"));
        assert_eq!(c.parsed()["server"]["port"], json!(7126));
        assert_eq!(
            c.files()[1],
            json!({"filename": "orrery.toml", "sections":
            ["server", "file_manager", "webcam front", "webcam back", "agent spoolman"]})
        );
    }

    #[test]
    fn toml_type_errors_name_the_file() {
        let mut c = Config::parse("[server]\n").unwrap();
        c.parse_toml("[server]\nport = \"7126\"\n", Path::new("/cfg/orrery.toml")).unwrap();
        let err = c.section("server").get_int("port", 0).unwrap_err().to_string();
        assert_eq!(err, "/cfg/orrery.toml: [server] port: expected a whole number, got \"7126\"");
        let mut c = Config::parse("[server]\n").unwrap();
        assert!(c.parse_toml("port = 1\n", Path::new("orrery.toml")).is_err());
        assert!(c.parse_toml("[server\n", Path::new("orrery.toml")).is_err());
    }

    #[test]
    fn globs() {
        assert!(glob_match("*.conf", "a.conf"));
        assert!(!glob_match("*.conf", "a.cfg"));
        assert!(glob_match("x?.conf", "x1.conf"));
    }

    #[test]
    fn merged_toml_excludes_unknown_moonraker_and_sanitizes_logs() {
        let mut c = Config::parse(
            r#"
[server]
host: 0.0.0.0
port: 7125
ssl_port: 7130

[machine]
provider: systemd_dbus
sudo_password: my-secret-password

[authorization]
force_logins: True
enable_api_key: False
trusted_clients:
  127.0.0.1
  10.0.0.0/8

[zeroconf]
mdns_hostname: voron
enable_ssdp: True

[power printer]
type: gpio

[mqtt]
address: localhost

[button sksm]
pin: !gpio72
on_press:
  {% do call_method("machine.shutdown") %}

[update_manager crowsnest]
type: git_repo
path: ~/crowsnest
origin: https://github.com/mainsail-crew/crowsnest.git
managed_services: crowsnest
"#,
        )
        .unwrap();
        c.parse_toml(
            r#"
[server]
port = 7126

[authorization.keys]
admin = ["homeassistant"]

[machine]
sudo_password = "inline-password"
"#,
            Path::new("orrery.toml"),
        )
        .unwrap();

        let merged = c.merged_toml().unwrap();
        assert_eq!(merged["server"]["port"].as_integer(), Some(7126));
        assert_eq!(merged["server"]["host"].as_str(), Some("0.0.0.0"));
        assert!(merged["server"].get("ssl_port").is_none());
        assert!(merged.get("power printer").is_none());
        assert!(merged.get("power").is_none());
        assert!(merged.get("mqtt").is_none());
        assert_eq!(merged["avahi"]["mdns_hostname"].as_str(), Some("voron"));
        assert!(merged["avahi"].get("enable_ssdp").is_none());
        assert_eq!(merged["moonraker_compat"]["legacy_key_role"].as_bool(), Some(false));
        assert_eq!(merged["button"]["sksm"]["on_press"][0].as_str(), Some("shutdown"));
        assert_eq!(merged["update_manager"]["crowsnest"]["managed_services"][0].as_str(), Some("crowsnest"));
        // merged_toml keeps [authorization.keys] for config upgrade.
        assert!(merged["authorization"].get("keys").is_some());

        // sanitized_toml_string removes [authorization.keys] and [machine] sudo_password.
        let logged = c.sanitized_toml_string().unwrap();
        let parsed_log: toml::Table = toml::from_str(&logged).unwrap();
        assert!(parsed_log["authorization"].get("keys").is_none());
        assert!(parsed_log["machine"].get("sudo_password").is_none());
        assert!(!logged.contains("homeassistant"));
        assert!(!logged.contains("my-secret-password"));
        assert!(!logged.contains("inline-password"));
    }

    #[test]
    fn analysis_converts_to_processor_and_update_manager_in_merged_toml() {
        let mut c = Config::parse(
            r#"
[analysis]
platform: rpi
enable_auto_analysis: True
enable_estimator_updates: True
estimator_timeout: 450
estimator_config: my_est.json
"#,
        )
        .unwrap();
        let merged = c.merged_toml().unwrap();
        assert_eq!(merged["presets"]["klipper_estimator"].as_bool(), Some(true));
        let proc = &merged["processor"]["klipper_estimator"];
        assert_eq!(
            proc["command"].as_array().unwrap(),
            &[
                toml::Value::String("orrery-processor-estimator".into()),
                toml::Value::String("--platform".into()),
                toml::Value::String("rpi".into()),
                toml::Value::String("--config-file".into()),
                toml::Value::String("my_est.json".into()),
            ]
        );
        assert_eq!(proc["timeout"].as_float(), Some(450.0));
        assert_eq!(proc["postprocess"].as_str(), Some("upload"));

        let um = &merged["update_manager"]["klipper_estimator"];
        assert_eq!(um["enabled"].as_bool(), Some(true));
        assert_eq!(um["asset"].as_str(), Some("klipper_estimator_rpi"));

        // orrery.toml overrides [analysis] options.
        c.parse_toml(
            r#"
[processor.klipper_estimator]
postprocess = "always"
"#,
            Path::new("orrery.toml"),
        )
        .unwrap();
        let merged2 = c.merged_toml().unwrap();
        assert_eq!(merged2["processor"]["klipper_estimator"]["postprocess"].as_str(), Some("always"));

        let bad_plat = Config::parse("[analysis]\nplatform: bogus\n").unwrap();
        assert!(bad_plat.merged_toml().is_err());

        let bad_timeout = Config::parse("[analysis]\nestimator_timeout: -5\n").unwrap();
        assert!(bad_timeout.merged_toml().is_err());

        // Minimal [analysis] enables klipper_estimator preset without redundant command.
        let minimal = Config::parse("[analysis]\n").unwrap();
        let merged_min = minimal.merged_toml().unwrap();
        assert_eq!(merged_min["presets"]["klipper_estimator"].as_bool(), Some(true));
        assert!(merged_min["processor"]["klipper_estimator"].get("command").is_none());
        assert_eq!(merged_min["processor"]["klipper_estimator"]["timeout"].as_float(), Some(600.0));
        assert_eq!(merged_min["processor"]["klipper_estimator"]["postprocess"].as_str(), Some("manual"));
        assert!(merged_min.get("update_manager").is_none());

        // Explicit [presets] klipper_estimator = false in orrery.toml overrides [analysis].
        let mut override_off = Config::parse("[analysis]\nenable_auto_analysis: True\n").unwrap();
        override_off.parse_toml("[presets]\nklipper_estimator = false\n", Path::new("orrery.toml")).unwrap();
        let merged_off = override_off.merged_toml().unwrap();
        assert_eq!(merged_off["presets"]["klipper_estimator"].as_bool(), Some(false));
    }
}
