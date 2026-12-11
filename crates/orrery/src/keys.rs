//! API keys (docs/design/2026-11-20-authorization.md, "Keys").
//!
//! The config is the list of keys:
//! - `[authorization.keys]`, which lists the keys for each role, such as
//!   `operator = ["homeassistant"]`. Each key's name is the one listed.
//! - Each `[agent.<name>]`, with the agent's rights. Its name is `agent.<name>`.
//! - `moonraker`: Moonraker's one API key, which Fluidd shows, with the role
//!   `[moonraker_compat] legacy_key_role` gives it ([`crate::compat`]).
//!
//! orrery makes each key's secret on startup, and keeps the secrets in a redb table of their
//! own, which `server.database.*` can't reach. A secret whose key is gone from the config is
//! deleted. An admin can read a key again, or rotate it. Creating or deleting a key in
//! `[authorization.keys]`, or changing its role, edits `orrery.toml` ([`crate::config_edit`]),
//! and takes effect at once (docs/design/2026-11-29-key-management.md).

use std::collections::HashMap;
use std::sync::{Mutex, RwLock};

use anyhow::{Result, bail};
use redb::{ReadableTable, TableDefinition};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::agents::Agents;
use crate::api::ApiError;
use crate::auth::{Access, Role};
use crate::compat::MoonrakerCompat;
use crate::config::Config;
use crate::database::Database;

/// `key name -> secret`.
pub(crate) const CREDENTIALS: TableDefinition<&str, &str> = TableDefinition::new("credentials");

/// The name of Fluidd's API key, Moonraker's one key.
pub const MOONRAKER_KEY: &str = "moonraker";

/// A key the config declares.
#[derive(Debug, Clone, PartialEq)]
struct Spec {
    name: String,
    role: Role,
    /// An agent's key speaks for the agent.
    agent: Option<String>,
}

/// A secret, with its digest for comparing.
struct Secret {
    secret: String,
    digest: [u8; 32],
}

impl Secret {
    fn new(secret: String) -> Self {
        let digest = Sha256::digest(secret.as_bytes()).into();
        Self { secret, digest }
    }
}

pub struct Keys {
    specs: RwLock<Vec<Spec>>,
    secrets: RwLock<HashMap<String, Secret>>,
    manage_lock: Mutex<()>,
}

impl Keys {
    /// Reads the declared keys, makes the missing secrets, and deletes the secrets of keys that
    /// are gone.
    pub fn new(config: &Config, agents: &Agents, compat: &MoonrakerCompat, db: &Database) -> Result<Self> {
        let specs = specs(config, agents, compat)?;
        let tx = db.raw().begin_write()?;
        let mut secrets = HashMap::new();
        {
            let mut table = tx.open_table(CREDENTIALS)?;
            let mut gone = Vec::new();
            for entry in table.iter()? {
                let (name, _) = entry?;
                let name = name.value().to_owned();
                if !specs.iter().any(|s| s.name == name) {
                    gone.push(name);
                }
            }
            for name in gone {
                table.remove(name.as_str())?;
                tracing::info!(target: "orrery::auth", "Deleted the key {name}: the config doesn't list it any more");
            }
            for spec in &specs {
                let existing = table.get(spec.name.as_str())?.map(|v| v.value().to_owned());
                let secret = match existing {
                    Some(s) => s,
                    None => {
                        let s = new_secret()?;
                        table.insert(spec.name.as_str(), s.as_str())?;
                        tracing::info!(target: "orrery::auth", "Made the key {} ({})", spec.name, spec.role);
                        s
                    }
                };
                secrets.insert(spec.name.clone(), Secret::new(secret));
            }
        }
        db.commit(tx)?;
        Ok(Self { specs: RwLock::new(specs), secrets: RwLock::new(secrets), manage_lock: Mutex::new(()) })
    }

    /// Serializes key management operations across config edits, database writes, and memory.
    pub fn lock_mutations(&self) -> std::sync::MutexGuard<'_, ()> {
        self.manage_lock.lock().expect("key manage lock")
    }

    /// The startup log line: every key, with its role.
    pub fn log_settings(&self) {
        let specs = self.specs.read().expect("specs lock");
        if specs.is_empty() {
            tracing::info!(target: "orrery::auth", "Authorization: no keys");
            return;
        }
        let list: Vec<String> = specs.iter().map(|s| format!("{} ({})", s.name, describe_role(s))).collect();
        tracing::info!(target: "orrery::auth", "Authorization: keys: {}", list.join(", "));
    }

    /// The rights a secret gives, or `None` for a secret that isn't a key's.
    pub fn lookup(&self, presented: &str) -> Option<Access> {
        let digest: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
        let secrets = self.secrets.read().expect("secrets lock");
        // Every key is compared, in constant time, so the time taken doesn't tell which matched.
        let mut found = None;
        for (name, secret) in secrets.iter() {
            if constant_time_eq(&secret.digest, &digest) {
                found = Some(name.clone());
            }
        }
        let specs = self.specs.read().expect("specs lock");
        let spec = specs.iter().find(|s| Some(&s.name) == found.as_ref())?;
        Some(Access {
            role: Some(spec.role),
            agent: spec.agent.clone(),
            trusted: false,
            key: Some(spec.name.clone()),
            source: format!("key {}", spec.name),
            ..Access::default()
        })
    }

    /// Each key's name and role, as the startup log shows them: `homeassistant` and
    /// `operator`, `agent.spoolman` and `agent spoolman`.
    pub fn list(&self) -> Vec<(String, String)> {
        self.specs.read().expect("specs lock").iter().map(|s| (s.name.clone(), describe_role(s))).collect()
    }

    /// The names of the keys the config declares.
    pub fn names(&self) -> Vec<String> {
        self.specs.read().expect("specs lock").iter().map(|s| s.name.clone()).collect()
    }

    /// Whether the config declares a key of this name.
    pub fn exists(&self, name: &str) -> bool {
        self.specs.read().expect("specs lock").iter().any(|s| s.name == name)
    }

    /// The role of a key that `[authorization.keys]` lists, or where the key is declared
    /// instead, for a refusal: an agent's table or `[moonraker_compat]`.
    pub fn listed_role(&self, name: &str) -> Result<Role, ApiError> {
        let specs = self.specs.read().expect("specs lock");
        match specs.iter().find(|s| s.name == name) {
            None => Err(ApiError::not_found(format!(
                "No key named {name}: keys are listed by role in orrery.toml's [authorization.keys]"
            ))),
            Some(Spec { agent: Some(agent), .. }) => Err(ApiError::bad_request(format!(
                "{name} is the agent {agent}'s key, which [agent.{agent}] in orrery.toml declares: set its role, or \
                 remove the agent, there"
            ))),
            Some(s) if s.name == MOONRAKER_KEY => Err(ApiError::bad_request(
                "moonraker is Moonraker's API key, which [moonraker_compat] legacy_key_role sets: set its role there, \
                 or false to turn it off",
            )),
            Some(s) => Ok(s.role),
        }
    }

    /// Adds a key that `orrery.toml` now lists, and returns its new secret.
    pub fn create(&self, db: &Database, name: &str, role: Role) -> Result<String> {
        let secret = new_secret()?;
        let tx = db.raw().begin_write()?;
        tx.open_table(CREDENTIALS)?.insert(name, secret.as_str())?;
        db.commit(tx)?;
        self.specs.write().expect("specs lock").push(Spec { name: name.to_owned(), role, agent: None });
        self.secrets.write().expect("secrets lock").insert(name.to_owned(), Secret::new(secret.clone()));
        Ok(secret)
    }

    /// Removes a key that `orrery.toml` no longer lists, with its secret.
    pub fn delete(&self, db: &Database, name: &str) -> Result<()> {
        let tx = db.raw().begin_write()?;
        tx.open_table(CREDENTIALS)?.remove(name)?;
        db.commit(tx)?;
        self.specs.write().expect("specs lock").retain(|s| s.name != name);
        self.secrets.write().expect("secrets lock").remove(name);
        Ok(())
    }

    /// Gives a key the role `orrery.toml` now lists it under.
    pub fn set_role(&self, name: &str, role: Role) {
        if let Some(spec) = self.specs.write().expect("specs lock").iter_mut().find(|s| s.name == name) {
            spec.role = role;
        }
    }

    /// A key's secret.
    pub fn get(&self, name: &str) -> Option<String> {
        self.secrets.read().expect("secrets lock").get(name).map(|s| s.secret.clone())
    }

    /// Gives a key a new secret, and returns it. The old secret stops working at once.
    pub fn rotate(&self, db: &Database, name: &str) -> Result<String> {
        if !self.exists(name) {
            bail!("No key named {name}");
        }
        let secret = new_secret()?;
        let tx = db.raw().begin_write()?;
        tx.open_table(CREDENTIALS)?.insert(name, secret.as_str())?;
        db.commit(tx)?;
        self.secrets.write().expect("secrets lock").insert(name.to_owned(), Secret::new(secret.clone()));
        Ok(secret)
    }
}

fn describe_role(spec: &Spec) -> String {
    match &spec.agent {
        Some(agent) if spec.role == Role::Viewer => format!("agent {agent}"),
        Some(agent) => format!("agent {agent}, {}", spec.role),
        None => spec.role.to_string(),
    }
}

/// The keys the config declares.
fn specs(config: &Config, agents: &Agents, compat: &MoonrakerCompat) -> Result<Vec<Spec>> {
    let mut specs = Vec::new();
    if let Some(section) = config.section_names("key ").first() {
        bail!(
            "[{section}]: keys are now listed by role in [authorization.keys], such as \
             operator = [\"homeassistant\"]. Move the key there."
        );
    }
    // The keys for each role, such as operator = ["homeassistant", "mobileraker"].
    for (role_name, list) in config.section_json("authorization keys").unwrap_or_default() {
        let Some(role) = Role::parse(&role_name) else {
            bail!(
                "[authorization.keys]: {role_name} isn't a role. Use viewer, operator, or admin, such as \
                 operator = [\"homeassistant\"]"
            );
        };
        let names: Vec<&Value> = match &list {
            Value::Array(items) => items.iter().collect(),
            other => vec![other],
        };
        for name in names {
            let Some(name) = name.as_str() else {
                bail!("[authorization.keys] {role_name}: {name} isn't a key name in quotes");
            };
            if !valid_name(name) {
                bail!("[authorization.keys] {role_name}: {name:?}: a key name may use letters, digits, '_' and '-'");
            }
            if name == MOONRAKER_KEY {
                bail!(
                    "[authorization.keys] {role_name}: the name moonraker is for Moonraker's API key, which \
                     [moonraker_compat] legacy_key_role sets"
                );
            }
            if let Some(other) = specs.iter().find(|s: &&Spec| s.name == name) {
                bail!(
                    "[authorization.keys]: the key {name} is listed under both {} and {role_name}. Keep one of them.",
                    other.role
                );
            }
            specs.push(Spec { name: name.to_owned(), role, agent: None });
        }
    }
    for agent in agents.configs() {
        specs.push(Spec { name: format!("agent.{}", agent.name), role: agent.role, agent: Some(agent.name.clone()) });
    }
    if let Some(role) = compat.api_key {
        specs.push(Spec { name: MOONRAKER_KEY.into(), role, agent: None });
    }
    Ok(specs)
}

/// Whether a key may have this name: letters, digits, `_` and `-`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// A new secret, in the format of Moonraker's API key: 32 lowercase hex characters, here 128
/// random bits. Clients check that format: Home Assistant's integration accepts only 32 letters
/// and digits (`config_flow.py:106`). No prefix, so a key doesn't say what made it.
fn new_secret() -> Result<String> {
    Ok(hex(&random_bytes::<16>()?))
}

/// `N` random bytes, from the kernel.
pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    let mut filled = 0;
    while filled < N {
        filled += rustix::rand::getrandom(&mut bytes[filled..], rustix::rand::GetRandomFlags::empty())?;
    }
    Ok(bytes)
}

/// Lowercase hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Compares in time that depends only on the length, so the time taken doesn't tell how much
/// of a secret matched.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Paths;

    fn setup(moonraker: &str, toml: &str, dir: &std::path::Path) -> (Config, Database) {
        let mut config = Config::parse(moonraker).unwrap();
        config.parse_toml(toml, std::path::Path::new("orrery.toml")).unwrap();
        let paths =
            Paths { data: dir.to_path_buf(), config_file: dir.join("moonraker.conf"), log_file: None, database: None };
        let db = Database::open(&config, &paths).unwrap();
        (config, db)
    }

    #[test]
    fn keys_follow_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let toml = "[authorization.keys]\noperator = [\"homeassistant\"]\n[agent.spoolman]\ncall_role = \"admin\"\n";
        let (config, db) = setup("", toml, dir.path());
        let (agents, _) = Agents::new(&config, None).unwrap();
        let keys = Keys::new(&config, &agents, &MoonrakerCompat::new(&config).unwrap(), &db).unwrap();
        let ha = keys.get("homeassistant").unwrap();
        assert!(ha.len() == 32 && ha.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()), "{ha}");
        assert_eq!(keys.get(MOONRAKER_KEY).unwrap().len(), 32);
        let access = keys.lookup(&ha).unwrap();
        assert_eq!((access.role, access.key.as_deref()), (Some(Role::Operator), Some("homeassistant")));
        let agent = keys.lookup(&keys.get("agent.spoolman").unwrap()).unwrap();
        assert_eq!((agent.role, agent.agent.as_deref()), (Some(Role::Viewer), Some("spoolman")));
        assert!(keys.lookup("0123456789abcdef0123456789abcdef").is_none());

        // A rotated key works, and the old one doesn't.
        let new = keys.rotate(&db, "homeassistant").unwrap();
        assert!(keys.lookup(&ha).is_none());
        assert!(keys.lookup(&new).is_some());
        assert!(keys.rotate(&db, "nobody").is_err());
        drop(keys);
        drop(db);

        // Secrets survive a restart; a key removed from the config is deleted. orrery.toml can
        // turn the moonraker key off as well as moonraker.conf can.
        let toml = "[moonraker_compat]\nlegacy_key_role = false\n[authorization.keys]\noperator = \"homeassistant\"\n";
        let (config, db) = setup("", toml, dir.path());
        let (agents, _) = Agents::new(&config, None).unwrap();
        let keys = Keys::new(&config, &agents, &MoonrakerCompat::new(&config).unwrap(), &db).unwrap();
        assert_eq!(keys.get("homeassistant").as_deref(), Some(new.as_str()));
        assert!(keys.get("agent.spoolman").is_none());
        assert!(keys.get(MOONRAKER_KEY).is_none());
    }

    #[test]
    fn key_lists_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        for toml in [
            "[key.ha]\nrole = \"operator\"\n",
            "[authorization.keys]\nagent = [\"ha\"]\n",
            "[authorization.keys]\nadmin = [\"moonraker\"]\n",
            "[authorization.keys]\nadmin = [\"ha\"]\nviewer = [\"ha\"]\n",
            "[authorization.keys]\nviewer = [\"agent.spoolman\"]\n",
        ] {
            let (config, db) = setup("", toml, dir.path());
            let (agents, _) = Agents::new(&config, None).unwrap();
            assert!(Keys::new(&config, &agents, &MoonrakerCompat::new(&config).unwrap(), &db).is_err(), "{toml}");
        }
    }
}
