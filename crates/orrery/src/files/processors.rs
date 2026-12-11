//! Processors: external tools that transform gcode or enrich its metadata
//! (docs/design/2026-11-27-file-tools.md). Configured via `[processor.<name>]` in `orrery.toml`.
//!
//! Every processor uses the same `<input> <work_dir>` contract as external readers and writes
//! only into its work folder, returning an [`Output`].

use std::path::Path;
use std::time::Duration;

use anyhow::{Result, bail};

use super::work::{DEFAULT_TIMEOUT, Output, WorkDir};
use crate::config::Config;

/// When a processor runs automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Postprocess {
    /// Run asynchronously in the background on upload / file watch / scan.
    Upload,
    /// Run synchronously on `start_print` if not yet processed.
    Print,
    /// Run asynchronously on upload/watch, and synchronously on `start_print` if not yet processed.
    Always,
    /// Only run when explicitly triggered.
    Manual,
}

impl Postprocess {
    pub fn runs_on_upload(self) -> bool {
        matches!(self, Self::Upload | Self::Always)
    }

    pub fn runs_on_print(self) -> bool {
        matches!(self, Self::Print | Self::Always)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Processor {
    pub name: String,
    command: Vec<String>,
    timeout: Duration,
    pub priority: i64,
    pub postprocess: Postprocess,
}

#[derive(Debug, Default)]
pub struct Processors {
    list: Vec<Processor>,
}

impl Processors {
    pub fn new(config: &Config) -> Result<Self> {
        let mut list = Vec::new();
        for section in config.section_names("processor ") {
            let name = section["processor ".len()..].to_owned();
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                bail!("[processor.{name}]: a processor name may use letters, digits, '_' and '-'");
            }
            let s = config.section(&section);
            if !s.get_bool("enabled", true)? {
                continue;
            }
            let command = match super::work::parse_command(&format!("processor.{name}"), s.get_value("command"))? {
                Some(w) => w,
                None => bail!("[processor.{name}]: command is missing: the program that processes gcode"),
            };
            let timeout = s.get_float("timeout", DEFAULT_TIMEOUT)?;
            if !(timeout > 0.0 && timeout.is_finite()) {
                bail!("[processor.{name}] timeout: expected a number of seconds above 0, got {timeout}");
            }
            let priority = s.get_int("priority", 0)?;
            let postprocess = match s.get_str("postprocess", "upload").to_lowercase().as_str() {
                "upload" => Postprocess::Upload,
                "print" => Postprocess::Print,
                "always" => Postprocess::Always,
                "manual" | "never" => Postprocess::Manual,
                other => {
                    bail!(
                        "[processor.{name}] postprocess: expected \"upload\", \"print\", \"always\", or \"manual\", got {other:?}"
                    )
                }
            };
            list.push(Processor { name, command, timeout: Duration::from_secs_f64(timeout), priority, postprocess });
        }
        // Moonraker `[analysis]` compat: synthesize `[processor.klipper_estimator]` if not
        // explicitly configured (including `enabled = false`) and compat isn't disabled.
        let compat_disabled = !config.section("moonraker_compat").get_bool("enabled", true)?;
        let has_explicit_estimator =
            config.section_names("processor ").iter().any(|s| s == "processor klipper_estimator");
        if !compat_disabled && !has_explicit_estimator && config.section_json("analysis").is_some() {
            let s = config.section("analysis");
            let timeout = s.get_float("estimator_timeout", 600.0)?;
            if !(timeout > 0.0 && timeout.is_finite()) {
                bail!("[analysis] estimator_timeout: expected a number of seconds above 0, got {timeout}");
            }
            let auto = s.get_bool("enable_auto_analysis", false)?;
            let postprocess = if auto { Postprocess::Upload } else { Postprocess::Manual };
            let mut command = vec!["orrery-processor-estimator".to_owned()];
            let platform = s.get_str("platform", "auto").to_ascii_lowercase();
            match platform.as_str() {
                "rpi" | "linux" | "osx" => {
                    command.push("--platform".to_owned());
                    command.push(platform);
                }
                "auto" | "" => {}
                other => bail!("[analysis] platform: expected rpi, linux, osx, or auto, got {other:?}"),
            }
            let est_cfg = s.get_str("estimator_config", "");
            if !est_cfg.is_empty() {
                command.push("--config-file".to_owned());
                command.push(est_cfg);
            }
            list.push(Processor {
                name: "klipper_estimator".to_owned(),
                command,
                timeout: Duration::from_secs_f64(timeout),
                priority: 0,
                postprocess,
            });
        }
        // Lower priority runs first; ties are broken alphabetically by name.
        list.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.name.cmp(&b.name)));
        Ok(Self { list })
    }

    pub fn iter(&self) -> impl Iterator<Item = &Processor> {
        self.list.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn has_upload(&self) -> bool {
        self.list.iter().any(|p| p.postprocess.runs_on_upload())
    }

    pub fn has_print(&self) -> bool {
        self.list.iter().any(|p| p.postprocess.runs_on_print())
    }
}

impl Processor {
    /// Runs the processor on `gcode`, writing into `work`.
    pub async fn process(&self, gcode: &Path, work: &WorkDir, cwd: &Path) -> Result<Output, String> {
        let input = work
            .link_input(gcode, ".gcode")
            .map_err(|e| format!("can't give the processor {}: {e}", gcode.display()))?;
        super::work::run_command(
            &format!("[processor.{}]", self.name),
            &self.command,
            &input,
            &work.dir,
            cwd,
            self.timeout,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(toml: &str) -> Config {
        let mut c = Config::parse("[server]\n").unwrap();
        c.parse_toml(toml, Path::new("orrery.toml")).unwrap();
        c
    }

    #[test]
    fn processors_are_ordered_by_priority_then_name() {
        let toml = r#"
[processor.zeta]
command = "z"
priority = 10

[processor.beta]
command = ["b", "--flag"]

[processor.alpha]
command = "a"

[processor.first]
command = "f"
priority = -5
postprocess = "print"

[processor.off]
command = "o"
enabled = false
"#;
        let p = Processors::new(&config(toml)).unwrap();
        let names: Vec<&str> = p.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["first", "alpha", "beta", "zeta"]);
        assert_eq!(p.list[0].postprocess, Postprocess::Print);
        assert_eq!(p.list[1].postprocess, Postprocess::Upload);
    }

    #[test]
    fn postprocess_modes_and_validation() {
        let toml = r#"
[processor.a]
command = "a"
postprocess = "always"
[processor.b]
command = "b"
postprocess = "manual"
[processor.c]
command = "c"
postprocess = "never"
"#;
        let p = Processors::new(&config(toml)).unwrap();
        assert_eq!(p.list[0].postprocess, Postprocess::Always);
        assert!(p.list[0].postprocess.runs_on_upload());
        assert!(p.list[0].postprocess.runs_on_print());
        assert_eq!(p.list[1].postprocess, Postprocess::Manual);
        assert!(!p.list[1].postprocess.runs_on_upload());
        assert!(!p.list[1].postprocess.runs_on_print());
        assert_eq!(p.list[2].postprocess, Postprocess::Manual);

        let err = |t: &str| Processors::new(&config(t)).unwrap_err().to_string();
        assert!(err("[processor.x]\n").contains("command is missing"));
        assert!(err("[processor.x]\ncommand = \"x\"\ntimeout = 0\n").contains("above 0"));
        assert!(err("[processor.x]\ncommand = \"x\"\npostprocess = \"bogus\"\n").contains("postprocess"));
    }

    #[test]
    fn moonraker_analysis_translates_to_processor_klipper_estimator() {
        let mut c = Config::parse(
            "[analysis]\nplatform: rpi\nenable_auto_analysis: True\nestimator_timeout: 420\nestimator_config: est.json\n",
        )
        .unwrap();
        let p = Processors::new(&c).unwrap();
        assert_eq!(p.list.len(), 1);
        assert_eq!(p.list[0].name, "klipper_estimator");
        assert_eq!(p.list[0].postprocess, Postprocess::Upload);
        assert_eq!(p.list[0].timeout, Duration::from_secs(420));
        assert_eq!(
            p.list[0].command,
            ["orrery-processor-estimator", "--platform", "rpi", "--config-file", "est.json"]
        );

        // Explicit [processor.klipper_estimator] enabled = false suppresses [analysis].
        c.parse_toml("[processor.klipper_estimator]\nenabled = false\n", Path::new("orrery.toml")).unwrap();
        let p = Processors::new(&c).unwrap();
        assert!(p.is_empty());

        // [moonraker_compat] enabled = false also suppresses [analysis].
        let mut c2 = Config::parse("[analysis]\nenable_auto_analysis: True\n").unwrap();
        c2.parse_toml("[moonraker_compat]\nenabled = false\n", Path::new("orrery.toml")).unwrap();
        let p2 = Processors::new(&c2).unwrap();
        assert!(p2.is_empty());

        let mut c3 = Config::parse("[analysis]\nenable_auto_analysis: True\n").unwrap();
        c3.parse_toml("[moonraker_compat]\nenabled = \"bogus\"\n", Path::new("orrery.toml")).unwrap();
        assert!(Processors::new(&c3).is_err());
    }

    #[tokio::test]
    async fn processor_runs_with_input_and_work_dir() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("proc");
        orrery_testkit::write_executable(
            &script,
            "#!/bin/sh\nsed 's/G28/G28 ; processed/' \"$1\" > \"$2/out.gcode\"\necho '{\"version\": 1, \"gcode\": \"out.gcode\", \"metadata\": {\"estimated_time\": 42}}'\n",
            0o755,
        );
        let proc = Processor {
            name: "est".into(),
            command: vec![script.to_string_lossy().into_owned()],
            timeout: Duration::from_secs(5),
            priority: 0,
            postprocess: Postprocess::Upload,
        };
        let file = dir.path().join("cube.gcode");
        std::fs::write(&file, "G28\n").unwrap();
        let work = WorkDir::new(dir.path()).unwrap();
        let out = proc.process(&file, &work, dir.path()).await.unwrap();
        assert_eq!(out.gcode.as_deref(), Some("out.gcode"));
        assert_eq!(out.metadata["estimated_time"], 42);
        assert_eq!(std::fs::read_to_string(work.dir.join("out.gcode")).unwrap(), "G28 ; processed\n");
    }
}
