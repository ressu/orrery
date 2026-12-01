//! `[moonraker_compat]`: what orrery does only so that clients written for Moonraker work.
//!
//! Compatibility is on when orrery reads a `moonraker.conf` or `orrery.toml` has the section,
//! unless `enabled = false`. Each feature can be turned off on its own (user, 2026-11-21):
//!
//! ```toml
//! [moonraker_compat]
//! legacy_key_role = "admin"        # Moonraker's one API key and its role; false: no such key
//! override_user_source = true      # Moonraker's replies call local users' source "moonraker"
//! install_service_alias = true     # `orrery setup` makes moonraker.service a name for orrery.service
//! register_remote_methods = true   # Moonraker's remote methods for Klipper's macros, as actions
//! power_operations_as_admin = true # shutdown_machine and reboot_machine run as admin from Klipper
//! override_version = "v0.9.0"      # every client's moonraker_version; unset: Mobileraker's only
//! ```
//!
//! OctoPrint's compatibility will get a section of its own.

use anyhow::{Result, bail};
use serde_json::Value;

use crate::auth::Role;
use crate::config::Config;

/// orrery's name for users whose password it checks.
pub const LOCAL_SOURCE: &str = "local";

/// Moonraker's name for them, which Fluidd needs to offer deleting a user or changing a
/// password (`fluidd/src/components/settings/auth/AuthSettings.vue:61`).
const MOONRAKER_SOURCE: &str = "moonraker";

/// The Moonraker version Orrery tells Mobileraker it is. Mobileraker reads cameras from
/// Moonraker's webcam API only from v0.8.0-80, and reads `orrery-v0.2.0` as 0.0.0
/// (`mobileraker/common/lib/data/repository/webcam_info_repository.dart`). Orrery's own
/// version follows, so Mobileraker's parser keeps the first three parts (user, 2026-11-27).
const MOBILERAKER_VERSION: &str = "v0.9.0-0-orrery";

/// What `server.info` reports as `moonraker_version`.
#[derive(Debug, Clone, PartialEq)]
pub enum ReportedVersion {
    /// Orrery's own version to every client.
    Orrery,
    /// A Moonraker version to Mobileraker, which identifies as `Mobileraker-<os>`, and
    /// Orrery's own to the others.
    Mobileraker,
    /// This, as written, to every client.
    Always(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct MoonrakerCompat {
    pub enabled: bool,
    /// The role of Moonraker's one API key, the key named `moonraker`. `None`: no such key.
    pub api_key: Option<Role>,
    /// Moonraker's replies call local users' source `moonraker`, which Fluidd needs.
    pub override_user_source: bool,
    /// `orrery setup` makes `moonraker.service` a name for `orrery.service`, so units that start
    /// or wait for Moonraker get orrery.
    pub install_service_alias: bool,
    /// Moonraker's remote methods, such as `shutdown_machine`, registered with Klipper, each
    /// running an action (docs/design/2026-11-23-buttons-and-actions.md).
    pub register_remote_methods: bool,
    /// `shutdown_machine` and `reboot_machine` from Klipper run as `admin`, as in Moonraker,
    /// where any macro may call them, while Klipper's connection keeps the `operator` role.
    pub power_operations_as_admin: bool,
    /// The `moonraker_version` that `server.info` reports.
    pub override_version: ReportedVersion,
}

impl MoonrakerCompat {
    pub fn new(config: &Config) -> Result<Self> {
        if config.toml_has("authorization", "enable_api_key") {
            bail!(
                "orrery.toml's [authorization] enable_api_key is now [moonraker_compat] legacy_key_role, which takes \
                 the key's role, such as legacy_key_role = \"admin\", or false for no key"
            );
        }
        let table = config.section_json("moonraker_compat");
        let enabled = match table.as_ref().and_then(|t| t.get("enabled")) {
            None => config.read_moonraker_conf() || table.is_some(),
            Some(Value::Bool(on)) => *on,
            Some(other) => bail!("[moonraker_compat] enabled: {other} isn't true or false"),
        };
        if !enabled {
            return Ok(Self {
                enabled,
                api_key: None,
                override_user_source: false,
                install_service_alias: false,
                register_remote_methods: false,
                power_operations_as_admin: false,
                override_version: ReportedVersion::Orrery,
            });
        }
        let api_key = match table.as_ref().and_then(|t| t.get("legacy_key_role")) {
            // Moonraker's own option, from moonraker.conf: on unless it's turned off.
            None => config.section("authorization").get_bool("enable_api_key", true)?.then_some(Role::Admin),
            Some(Value::Bool(false)) => None,
            Some(Value::String(role)) => Some(Role::parse(role).ok_or_else(|| {
                anyhow::anyhow!(
                    "[moonraker_compat] legacy_key_role: {role:?} isn't a role. Use viewer, operator, or admin, or \
                     false for no key"
                )
            })?),
            Some(other) => bail!(
                "[moonraker_compat] legacy_key_role: {other} isn't a role. Use a role such as \"admin\", or false for \
                 no key"
            ),
        };
        let flag = |key: &str| match table.as_ref().and_then(|t| t.get(key)) {
            None => Ok(true),
            Some(Value::Bool(on)) => Ok(*on),
            Some(other) => Err(anyhow::anyhow!("[moonraker_compat] {key}: {other} isn't true or false")),
        };
        let override_version = match table.as_ref().and_then(|t| t.get("override_version")) {
            None | Some(Value::Bool(true)) => ReportedVersion::Mobileraker,
            Some(Value::Bool(false)) => ReportedVersion::Orrery,
            Some(Value::String(v)) if !v.trim().is_empty() => ReportedVersion::Always(v.clone()),
            Some(other) => bail!(
                "[moonraker_compat] override_version: {other} isn't a version. Use one such as \"v0.9.0-0-orrery\", \
                 or false for Orrery's own"
            ),
        };
        Ok(Self {
            override_version,
            enabled,
            api_key,
            override_user_source: flag("override_user_source")?,
            install_service_alias: flag("install_service_alias")?,
            register_remote_methods: flag("register_remote_methods")?,
            power_operations_as_admin: flag("power_operations_as_admin")?,
        })
    }

    /// `server.info`'s `moonraker_version` for a client that identified as `client` in
    /// `server.connection.identify`.
    pub fn moonraker_version(&self, client: Option<&str>) -> String {
        let own = || format!("orrery-{}", orrery_build::VERSION);
        match &self.override_version {
            ReportedVersion::Always(v) => v.clone(),
            ReportedVersion::Mobileraker if client.is_some_and(is_mobileraker) => {
                format!("{MOBILERAKER_VERSION}-{}", orrery_build::VERSION)
            }
            _ => own(),
        }
    }

    /// The name of a user's source in Moonraker's replies.
    pub fn source_name<'a>(&self, source: &'a str) -> &'a str {
        if source == LOCAL_SOURCE && self.override_user_source { MOONRAKER_SOURCE } else { source }
    }

    /// The source a client names in `access.login`, as orrery calls it.
    pub fn parse_source(&self, name: &str) -> String {
        if name == self.source_name(LOCAL_SOURCE) { LOCAL_SOURCE.to_owned() } else { name.to_owned() }
    }

    pub fn log_settings(&self) {
        if !self.enabled {
            tracing::info!(target: "orrery::auth", "Moonraker compatibility: off");
            return;
        }
        let key = match self.api_key {
            Some(role) => format!("API key moonraker ({role})"),
            None => "no API key".to_owned(),
        };
        tracing::info!(
            target: "orrery::auth",
            "Moonraker compatibility: {key}; local users show as source {}",
            self.source_name(LOCAL_SOURCE)
        );
    }
}

/// Mobileraker's app names itself `Mobileraker-android`, `Mobileraker-ios`, and so on
/// (`mobileraker/common/lib/network/json_rpc_client.dart`).
fn is_mobileraker(client: &str) -> bool {
    client.get(..11).is_some_and(|p| p.eq_ignore_ascii_case("mobileraker"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compat(moonraker: Option<&str>, toml: &str) -> Result<MoonrakerCompat> {
        let mut config = match moonraker {
            Some(text) => Config::parse(text).unwrap(),
            None => Config::default(),
        };
        config.parse_toml(toml, std::path::Path::new("orrery.toml")).unwrap();
        MoonrakerCompat::new(&config)
    }

    #[test]
    fn defaults_follow_moonraker_conf() {
        let c = compat(Some(""), "").unwrap();
        assert_eq!((c.enabled, c.api_key, c.source_name(LOCAL_SOURCE)), (true, Some(Role::Admin), "moonraker"));
        let c = compat(Some("[authorization]\nenable_api_key: False\n"), "").unwrap();
        assert_eq!((c.enabled, c.api_key), (true, None));
        assert!(!compat(Some(""), "[moonraker_compat]\nenabled = false\n").unwrap().enabled);
        // Without moonraker.conf or [moonraker_compat], compatibility is off by default.
        assert!(!compat(None, "").unwrap().enabled);
        assert!(compat(None, "[moonraker_compat]\n").unwrap().enabled);
        assert!(compat(None, "[moonraker_compat]\nenabled = true\n").unwrap().enabled);
        assert!(!compat(None, "[moonraker_compat]\nenabled = false\n").unwrap().enabled);
    }

    #[test]
    fn features_turn_off_one_by_one() {
        let c = compat(Some(""), "[moonraker_compat]\nlegacy_key_role = false\n").unwrap();
        assert_eq!((c.api_key, c.source_name(LOCAL_SOURCE)), (None, "moonraker"));
        // Old name legacy_api_key has no fallback or alias.
        let c = compat(Some(""), "[moonraker_compat]\nlegacy_api_key = false\n").unwrap();
        assert_eq!(c.api_key, Some(Role::Admin));
        let c = compat(Some(""), "[moonraker_compat]\nlegacy_key_role = \"operator\"\noverride_user_source = false\n")
            .unwrap();
        assert_eq!((c.api_key, c.source_name(LOCAL_SOURCE)), (Some(Role::Operator), "local"));
        assert_eq!(c.parse_source("moonraker"), "moonraker");
        let c = compat(Some(""), "[moonraker_compat]\nenabled = false\n").unwrap();
        assert_eq!((c.enabled, c.api_key, c.source_name(LOCAL_SOURCE)), (false, None, "local"));
        assert!(!c.install_service_alias);
        assert!(compat(Some(""), "").unwrap().install_service_alias);
        assert!(
            !compat(Some(""), "[moonraker_compat]\ninstall_service_alias = false\n").unwrap().install_service_alias
        );
        assert!(compat(Some(""), "").unwrap().register_remote_methods);
        assert!(
            !compat(Some(""), "[moonraker_compat]\nregister_remote_methods = false\n").unwrap().register_remote_methods
        );
        assert!(compat(Some(""), "").unwrap().power_operations_as_admin);
        assert!(
            !compat(Some(""), "[moonraker_compat]\npower_operations_as_admin = false\n")
                .unwrap()
                .power_operations_as_admin
        );
        assert_eq!(compat(Some(""), "").unwrap().source_name(LOCAL_SOURCE), "moonraker");
        // Mobileraker gets a Moonraker version, unless one is set for everyone, or none.
        let own = format!("orrery-{}", orrery_build::VERSION);
        let c = compat(Some(""), "").unwrap();
        assert_eq!(
            c.moonraker_version(Some("Mobileraker-android")),
            format!("v0.9.0-0-orrery-{}", orrery_build::VERSION)
        );
        assert_eq!((c.moonraker_version(Some("Fluidd")), c.moonraker_version(None)), (own.clone(), own.clone()));
        let c = compat(Some(""), "[moonraker_compat]\noverride_version = \"v0.11.0-0-g1\"\n").unwrap();
        assert_eq!(
            (c.moonraker_version(Some("Fluidd")), c.moonraker_version(None)),
            ("v0.11.0-0-g1".into(), "v0.11.0-0-g1".into())
        );
        let c = compat(Some(""), "[moonraker_compat]\noverride_version = false\n").unwrap();
        assert_eq!(c.moonraker_version(Some("Mobileraker-ios")), own);
        assert_eq!(
            compat(Some(""), "[moonraker_compat]\nenabled = false\n")
                .unwrap()
                .moonraker_version(Some("Mobileraker-ios")),
            own
        );
        for bad in [
            "[moonraker_compat]\nlegacy_key_role = \"owner\"\n",
            "[moonraker_compat]\nlegacy_key_role = true\n",
            "[moonraker_compat]\noverride_user_source = \"moonraker\"\n",
            "[moonraker_compat]\ninstall_service_alias = \"yes\"\n",
            "[moonraker_compat]\nregister_remote_methods = \"yes\"\n",
            "[moonraker_compat]\npower_operations_as_admin = \"yes\"\n",
            "[moonraker_compat]\noverride_version = \"\"\n",
            "[moonraker_compat]\noverride_version = 9\n",
            "[authorization]\nenable_api_key = false\n",
        ] {
            assert!(compat(Some(""), bad).is_err(), "{bad}");
        }
    }
}
