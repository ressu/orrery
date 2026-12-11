//! `[presets]`: named bundles of built-in processors and optional update-manager entries.
//!
//! Each preset has a default enabled state (`true` for built-in format/metadata processors,
//! `false` for optional integrations such as `klipper_estimator`). `[presets]` in `orrery.toml`
//! toggles presets on or off with booleans; `[processor.<name>]` and `[update_manager.<name>]`
//! can still override any field of an enabled preset or disable just that part with
//! `enabled = false`.

use std::path::Path;

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::files::processors::Postprocess;
use crate::files::work::DEFAULT_TIMEOUT;

/// Default priority for built-in format processors so they run before `gcode_metadata` (`-50`)
/// and default `priority = 0` G-code processors.
const BUILT_IN_PRIORITY: i64 = -100;

/// Default priority for `gcode_metadata` so it runs after format processors (`-100`) and
/// synchronously on upload (`< 0`), before default `priority = 0` G-code processors.
const METADATA_PRIORITY: i64 = -50;

/// Upstream GitHub repository for `klipper_estimator`.
pub const KLIPPER_ESTIMATOR_REPO: &str = "Annex-Engineering/klipper_estimator";

/// All known preset names, in display order.
pub const PRESET_NAMES: &[&str] = &["ufp", "gcode_3mf", "bgcode", "gcode_metadata", "klipper_estimator"];

#[derive(Debug, Clone, PartialEq)]
pub enum PresetCommand {
    Ufp,
    Sliced3mf,
    Bgcode,
    GcodeMetadata,
    Words(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct PresetProcessor {
    pub extension: Option<&'static str>,
    pub command: PresetCommand,
    pub priority: i64,
    pub timeout: f64,
    pub postprocess: Postprocess,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PresetUpdateManager {
    pub repo: &'static str,
    pub is_system_service: bool,
    pub install: bool,
    pub asset: String,
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ResolvedPreset {
    pub name: &'static str,
    pub enabled: bool,
    pub processor: Option<PresetProcessor>,
    pub update_manager: Option<PresetUpdateManager>,
}

/// Resolved `[presets]` configuration.
#[derive(Debug, Clone)]
pub struct Presets {
    list: Vec<ResolvedPreset>,
}

/// Parsed `[analysis]` Moonraker compatibility options.
#[derive(Debug, Clone, PartialEq)]
pub struct AnalysisCompat {
    pub platform: Option<String>,
    pub platform_asset: Option<String>,
    pub estimator_config: Option<String>,
    pub timeout: Option<f64>,
    pub auto_analysis: bool,
    pub estimator_updates: Option<bool>,
}

/// Maps `(os, arch)` to the release asset name for `klipper_estimator`.
pub fn estimator_asset_for(os: &str, arch: &str) -> String {
    if os == "macos" {
        "klipper_estimator_osx".into()
    } else {
        match arch {
            "aarch64" | "armv7l" | "arm" => "klipper_estimator_rpi".into(),
            "x86_64" => "klipper_estimator_linux".into(),
            other => format!("klipper_estimator_{other}"),
        }
    }
}

pub fn estimator_default_asset() -> String {
    estimator_asset_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// Parses Moonraker `[analysis]` options from raw key-value pairs (used by `orrery config upgrade`).
pub fn parse_analysis_options(section: &str, options: &[(String, String)]) -> Result<AnalysisCompat> {
    let mut platform = None;
    let mut platform_asset = None;
    if let Some((_, raw)) = options.iter().find(|(k, _)| k == "platform") {
        let p = raw.trim().to_ascii_lowercase();
        match p.as_str() {
            "rpi" | "linux" | "osx" => {
                platform_asset = Some(format!("klipper_estimator_{p}"));
                platform = Some(p);
            }
            "auto" | "" => {}
            _ => bail!("[analysis] platform: expected rpi, linux, osx, or auto, got {p:?}"),
        }
    }

    let estimator_config = options
        .iter()
        .find(|(k, _)| k == "estimator_config")
        .map(|(_, raw)| raw.trim().to_owned())
        .filter(|s| !s.is_empty());

    let timeout = match options.iter().find(|(k, _)| k == "estimator_timeout") {
        Some((_, raw)) => {
            let secs = raw
                .trim()
                .parse::<f64>()
                .map_err(|_| anyhow::anyhow!("[{section}] estimator_timeout: expected a number, got {raw:?}"))?;
            if !(secs > 0.0 && secs.is_finite()) {
                bail!("[analysis] estimator_timeout: expected a number of seconds above 0, got {secs}");
            }
            Some(secs)
        }
        None => None,
    };

    let auto_analysis = match options.iter().find(|(k, _)| k == "enable_auto_analysis") {
        Some((_, raw)) => parse_ini_bool(section, "enable_auto_analysis", raw)?,
        None => false,
    };

    let estimator_updates = match options.iter().find(|(k, _)| k == "enable_estimator_updates") {
        Some((_, raw)) => Some(parse_ini_bool(section, "enable_estimator_updates", raw)?),
        None => None,
    };

    Ok(AnalysisCompat { platform, platform_asset, estimator_config, timeout, auto_analysis, estimator_updates })
}

impl AnalysisCompat {
    /// Extra CLI arguments to pass to `orrery-processor-estimator`, if any.
    pub fn command_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(p) = &self.platform {
            args.push("--platform".to_owned());
            args.push(p.clone());
        }
        if let Some(cfg) = &self.estimator_config {
            args.push("--config-file".to_owned());
            args.push(cfg.clone());
        }
        args
    }

    /// Full `command` array for `[processor.klipper_estimator]`.
    pub fn command(&self) -> Vec<String> {
        let mut cmd = vec!["orrery-processor-estimator".to_owned()];
        cmd.extend(self.command_args());
        cmd
    }
}

fn parse_ini_bool(section: &str, key: &str, raw: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" => Ok(false),
        _ => bail!("[{section}] {key}: expected true or false, got {raw:?}"),
    }
}

fn parse_analysis_section(config: &Config) -> Result<AnalysisCompat> {
    let s = config.section("analysis");
    let platform_raw = s.get_str("platform", "auto").to_ascii_lowercase();
    let (platform, platform_asset) = match platform_raw.as_str() {
        "rpi" | "linux" | "osx" => {
            let asset = format!("klipper_estimator_{platform_raw}");
            (Some(platform_raw), Some(asset))
        }
        "auto" | "" => (None, None),
        other => bail!("[analysis] platform: expected rpi, linux, osx, or auto, got {other:?}"),
    };

    let timeout_val = s.get_float("estimator_timeout", 600.0)?;
    if !(timeout_val > 0.0 && timeout_val.is_finite()) {
        bail!("[analysis] estimator_timeout: expected a number of seconds above 0, got {timeout_val}");
    }

    let auto_analysis = s.get_bool("enable_auto_analysis", false)?;
    let estimator_updates = if config.section_json("analysis").is_some_and(|m| m.contains_key("enable_estimator_updates"))
    {
        Some(s.get_bool("enable_estimator_updates", true)?)
    } else {
        None
    };
    let estimator_config = {
        let cfg = s.get_str("estimator_config", "");
        if cfg.is_empty() { None } else { Some(cfg) }
    };

    Ok(AnalysisCompat {
        platform,
        platform_asset,
        estimator_config,
        timeout: Some(timeout_val),
        auto_analysis,
        estimator_updates,
    })
}

fn compat_enabled(config: &Config) -> Result<bool> {
    if config.section_json("moonraker_compat").is_none() {
        return Ok(true);
    }
    config.section("moonraker_compat").get_bool("enabled", true)
}

fn default_presets() -> Vec<ResolvedPreset> {
    vec![
        ResolvedPreset {
            name: "ufp",
            enabled: true,
            processor: Some(PresetProcessor {
                extension: Some(".ufp"),
                command: PresetCommand::Ufp,
                priority: BUILT_IN_PRIORITY,
                timeout: DEFAULT_TIMEOUT,
                postprocess: Postprocess::Always,
            }),
            update_manager: None,
        },
        ResolvedPreset {
            name: "gcode_3mf",
            enabled: true,
            processor: Some(PresetProcessor {
                extension: Some(".gcode.3mf"),
                command: PresetCommand::Sliced3mf,
                priority: BUILT_IN_PRIORITY,
                timeout: DEFAULT_TIMEOUT,
                postprocess: Postprocess::Always,
            }),
            update_manager: None,
        },
        ResolvedPreset {
            name: "bgcode",
            enabled: true,
            processor: Some(PresetProcessor {
                extension: Some(".bgcode"),
                command: PresetCommand::Bgcode,
                priority: BUILT_IN_PRIORITY,
                timeout: DEFAULT_TIMEOUT,
                postprocess: Postprocess::Always,
            }),
            update_manager: None,
        },
        ResolvedPreset {
            name: "gcode_metadata",
            enabled: true,
            processor: Some(PresetProcessor {
                extension: None,
                command: PresetCommand::GcodeMetadata,
                priority: METADATA_PRIORITY,
                timeout: DEFAULT_TIMEOUT,
                postprocess: Postprocess::Always,
            }),
            update_manager: None,
        },
        ResolvedPreset {
            name: "klipper_estimator",
            enabled: false,
            processor: Some(PresetProcessor {
                extension: None,
                command: PresetCommand::Words(vec!["orrery-processor-estimator".to_owned()]),
                priority: 0,
                timeout: DEFAULT_TIMEOUT,
                postprocess: Postprocess::Always,
            }),
            update_manager: Some(PresetUpdateManager {
                repo: KLIPPER_ESTIMATOR_REPO,
                is_system_service: false,
                install: true,
                asset: estimator_default_asset(),
                enabled: None,
            }),
        },
    ]
}

impl Presets {
    /// Parses `[presets]` and Moonraker `[analysis]` compatibility from `config`.
    pub fn from_config(config: &Config) -> Result<Self> {
        if let Some(sub) = config.section_names("presets ").into_iter().next() {
            let child = &sub["presets ".len()..];
            bail!("[presets.{child}]: presets are boolean options inside [presets], not subtables");
        }

        let mut list = default_presets();
        let mut explicit_estimator = false;

        if let Some(map) = config.section_json("presets") {
            let section = config.section("presets");
            for key in map.keys() {
                let Some(preset) = list.iter_mut().find(|p| p.name == key) else {
                    bail!(
                        "[presets] {key}: unknown preset (available: {})",
                        PRESET_NAMES.join(", ")
                    );
                };
                preset.enabled = section.get_bool(key, preset.enabled)?;
                if preset.name == "klipper_estimator" {
                    explicit_estimator = true;
                }
            }
        }

        if compat_enabled(config)? && config.section_json("analysis").is_some() {
            let analysis = parse_analysis_section(config)?;
            if let Some(est) = list.iter_mut().find(|p| p.name == "klipper_estimator") {
                if !explicit_estimator {
                    est.enabled = true;
                }
                if est.enabled {
                    if let Some(proc) = &mut est.processor {
                        proc.command = PresetCommand::Words(analysis.command());
                        if let Some(t) = analysis.timeout {
                            proc.timeout = t;
                        }
                        proc.postprocess =
                            if analysis.auto_analysis { Postprocess::Upload } else { Postprocess::Manual };
                    }
                    if let Some(um) = &mut est.update_manager {
                        if let Some(asset) = analysis.platform_asset {
                            um.asset = asset;
                        }
                        if let Some(enabled) = analysis.estimator_updates {
                            um.enabled = Some(enabled);
                        }
                    }
                }
            }
        }

        Ok(Self { list })
    }

    /// Whether a preset is enabled.
    pub fn is_enabled(&self, name: &str) -> bool {
        self.list.iter().any(|p| p.name == name && p.enabled)
    }

    /// Active presets that define a `[processor.<name>]`.
    pub fn processors(&self) -> impl Iterator<Item = (&'static str, &PresetProcessor)> {
        self.list
            .iter()
            .filter(|p| p.enabled)
            .filter_map(|p| p.processor.as_ref().map(|proc| (p.name, proc)))
    }

    /// Names of active presets that define an `[update_manager.<name>]`.
    pub fn update_manager_names(&self) -> impl Iterator<Item = &'static str> {
        self.list
            .iter()
            .filter(|p| p.enabled && p.update_manager.is_some())
            .map(|p| p.name)
    }

    /// Generated `[update_manager.<name>]` options and trusted-key list for an active preset.
    pub fn update_manager_config(&self, name: &str, data_dir: &Path) -> Option<(Map<String, Value>, Vec<String>)> {
        let preset = self.list.iter().find(|p| p.name == name && p.enabled)?;
        let um = preset.update_manager.as_ref()?;
        let mut options = Map::new();
        options.insert("type".into(), json!("executable"));
        options.insert("repo".into(), json!(um.repo));
        options.insert("path".into(), json!(data_dir.join("tools").join(name).to_string_lossy().into_owned()));
        options.insert("is_system_service".into(), json!(um.is_system_service));
        options.insert("install".into(), json!(um.install));
        options.insert("asset".into(), json!(um.asset));
        if let Some(enabled) = um.enabled {
            options.insert("enabled".into(), json!(enabled));
        }
        // `repo` is intentionally omitted from `trusted_keys` so `repo_pinned` stays false
        // unless `orrery.toml` explicitly sets `repo` or `origin`.
        let trusted_keys = vec!["install".into(), "asset".into()];
        Some((options, trusted_keys))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(moonraker: &str, toml: &str) -> Result<Presets> {
        let mut c = Config::parse(moonraker).unwrap();
        if !toml.is_empty() {
            c.parse_toml(toml, Path::new("orrery.toml")).unwrap();
        }
        Presets::from_config(&c)
    }

    #[test]
    fn defaults_and_boolean_toggles() {
        let p = parse("", "").unwrap();
        assert!(p.is_enabled("ufp"));
        assert!(p.is_enabled("gcode_3mf"));
        assert!(p.is_enabled("bgcode"));
        assert!(p.is_enabled("gcode_metadata"));
        assert!(!p.is_enabled("klipper_estimator"));

        let p2 = parse("", "[presets]\nufp = false\nklipper_estimator = true\n").unwrap();
        assert!(!p2.is_enabled("ufp"));
        assert!(p2.is_enabled("gcode_3mf"));
        assert!(p2.is_enabled("klipper_estimator"));
        assert_eq!(p2.update_manager_names().collect::<Vec<_>>(), vec!["klipper_estimator"]);
    }

    #[test]
    fn rejects_unknown_preset_and_non_boolean_and_subtable() {
        let err = parse("", "[presets]\nunknown_tool = true\n").unwrap_err().to_string();
        assert!(err.contains("unknown preset"), "{err}");

        let err = parse("", "[presets]\nufp = \"yes\"\n").unwrap_err().to_string();
        assert!(err.contains("expected true or false"), "{err}");

        let err = parse("", "[presets.ufp]\nenabled = false\n").unwrap_err().to_string();
        assert!(err.contains("not subtables"), "{err}");
    }

    #[test]
    fn analysis_compat_enables_and_configures_klipper_estimator() {
        let p = parse(
            "[analysis]\nplatform: rpi\nenable_auto_analysis: True\nenable_estimator_updates: False\nestimator_timeout: 420\nestimator_config: est.json\n",
            "",
        )
        .unwrap();
        assert!(p.is_enabled("klipper_estimator"));
        let (_, proc) = p.processors().find(|(n, _)| *n == "klipper_estimator").unwrap();
        assert_eq!(
            proc.command,
            PresetCommand::Words(vec![
                "orrery-processor-estimator".into(),
                "--platform".into(),
                "rpi".into(),
                "--config-file".into(),
                "est.json".into(),
            ])
        );
        assert_eq!(proc.timeout, 420.0);
        assert_eq!(proc.postprocess, Postprocess::Upload);

        let (um, trusted) = p.update_manager_config("klipper_estimator", Path::new("/data")).unwrap();
        assert_eq!(um["asset"], "klipper_estimator_rpi");
        assert_eq!(um["enabled"], false);
        assert_eq!(um["path"], "/data/tools/klipper_estimator");
        assert!(!trusted.contains(&"repo".to_string()));

        // Explicit [presets] klipper_estimator = false in orrery.toml overrides [analysis].
        let p_off = parse("[analysis]\nenable_auto_analysis: True\n", "[presets]\nklipper_estimator = false\n").unwrap();
        assert!(!p_off.is_enabled("klipper_estimator"));
    }

    #[test]
    fn estimator_platform_asset_mapping() {
        assert_eq!(estimator_asset_for("linux", "aarch64"), "klipper_estimator_rpi");
        assert_eq!(estimator_asset_for("linux", "armv7l"), "klipper_estimator_rpi");
        assert_eq!(estimator_asset_for("linux", "arm"), "klipper_estimator_rpi");
        assert_eq!(estimator_asset_for("linux", "x86_64"), "klipper_estimator_linux");
        assert_eq!(estimator_asset_for("macos", "aarch64"), "klipper_estimator_osx");
        assert_eq!(estimator_asset_for("macos", "x86_64"), "klipper_estimator_osx");
    }
}
