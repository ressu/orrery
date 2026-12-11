//! `orrery-processor-estimator`: Orrery processor wrapper for `klipper_estimator`.
//!
//! Accepts Orrery's `<input> <work_dir>` contract, copies `<input>` into `<work_dir>`,
//! runs `klipper_estimator --config_file <cfg> post-process <work_gcode>`, and prints
//! Orrery's `Output` JSON (`version = 1`) on stdout.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};
use clap::Parser;
use regex::Regex;
use serde_json::{Map, json};

#[derive(Parser)]
#[command(
    name = "orrery-processor-estimator",
    version = orrery_build::LONG_VERSION,
    about = "Orrery file processor wrapper for klipper_estimator"
)]
struct Cli {
    /// Path to the klipper_estimator binary.
    #[arg(long, value_name = "path")]
    estimator: Option<PathBuf>,
    /// Platform suffix when locating the bundled klipper_estimator binary (rpi, linux, osx, auto).
    #[arg(long, default_value = "auto")]
    platform: String,
    /// Path to the klipper_estimator JSON config file (relative paths resolve under <data>/config).
    #[arg(long = "config-file", visible_alias = "estimator-config", value_name = "path")]
    config_file: Option<PathBuf>,
    /// Printer data folder (inferred from work_dir if omitted).
    #[arg(short = 'd', long = "data", env = "ORRERY_DATA_PATH", value_name = "data folder")]
    data_path: Option<PathBuf>,
    /// Input G-code file path (must not be modified in place).
    input: PathBuf,
    /// Processor work directory.
    work_dir: PathBuf,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("orrery-processor-estimator: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn infer_data_dir(cli_data: Option<&Path>, work_dir: &Path) -> Result<PathBuf> {
    if let Some(d) = cli_data {
        return orrery::expand_home(d);
    }
    if let Some(parent) = work_dir.parent()
        && parent.file_name().is_some_and(|n| n == ".orrery-work")
        && let Some(data) = parent.parent()
    {
        return Ok(data.to_path_buf());
    }
    orrery::expand_home(Path::new("~/printer_data"))
}

fn resolve_estimator(cli: &Cli, data_dir: &Path) -> Result<PathBuf> {
    if let Some(est) = &cli.estimator {
        return orrery::expand_home(est);
    }
    let asset = orrery::presets::parse_estimator_platform(&cli.platform)
        .with_context(|| format!("invalid --platform {:?}", cli.platform))?
        .or_else(|| orrery::presets::known_estimator_asset_for(std::env::consts::OS, std::env::consts::ARCH));
    if let Some(asset) = asset {
        let bundled = data_dir.join("tools/klipper_estimator").join(asset);
        if bundled.is_file() {
            return Ok(bundled);
        }
    }
    Ok(PathBuf::from("klipper_estimator"))
}

fn resolve_config_file(cli: &Cli, data_dir: &Path) -> Result<PathBuf> {
    if let Some(cfg) = &cli.config_file {
        let expanded = orrery::expand_home(cfg)?;
        if expanded.is_relative() {
            let under_config = data_dir.join("config").join(&expanded);
            if under_config.is_file() || !expanded.is_file() {
                return Ok(under_config);
            }
        }
        return Ok(expanded);
    }
    Ok(data_dir.join("tools/klipper_estimator/default_estimator_cfg.json"))
}

fn parse_estimate_stdout(stdout: &str) -> Option<f64> {
    let re = Regex::new(r"Minimal time:.*\(([0-9]*\.?[0-9]+)s\)").ok()?;
    re.captures(stdout).and_then(|c| c[1].parse::<f64>().ok())
}

fn run(cli: Cli) -> Result<()> {
    let result = run_to_value(&cli)?;
    println!("{result}");
    Ok(())
}

fn run_to_value(cli: &Cli) -> Result<serde_json::Value> {
    let data_dir = infer_data_dir(cli.data_path.as_deref(), &cli.work_dir)?;
    let estimator = resolve_estimator(cli, &data_dir)?;
    let config_file = resolve_config_file(cli, &data_dir)?;
    if !config_file.is_file() {
        if cli.config_file.is_some() {
            bail!("klipper_estimator config file {} does not exist", config_file.display());
        }
        bail!(
            "klipper_estimator config file {} does not exist (waiting for Klippy Ready?)",
            config_file.display()
        );
    }
    fs::create_dir_all(&cli.work_dir)
        .with_context(|| format!("creating work dir {}", cli.work_dir.display()))?;

    let output_name = "output.gcode";
    let work_gcode = cli.work_dir.join(output_name);
    fs::copy(&cli.input, &work_gcode)
        .with_context(|| format!("copying {} to {}", cli.input.display(), work_gcode.display()))?;

    let status = Command::new(&estimator)
        .arg("--config_file")
        .arg(&config_file)
        .arg("post-process")
        .arg(&work_gcode)
        .output()
        .with_context(|| format!("running {}", estimator.display()))?;
    if !status.status.success() {
        let stderr = orrery::files::work::sanitize_stderr(&status.stderr);
        if stderr.is_empty() {
            bail!("{} failed with {}", estimator.display(), status.status);
        } else {
            bail!("{stderr}");
        }
    }

    let gcode_text = orrery::files::metadata::read_head_and_tail(&work_gcode)?;
    let mut estimated_time = orrery::files::metadata::extract_estimated_time_from_str(&gcode_text);
    if estimated_time.is_none() {
        let est_out = Command::new(&estimator)
            .arg("--config_file")
            .arg(&config_file)
            .arg("estimate")
            .arg(&work_gcode)
            .output();
        if let Ok(out) = est_out
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(secs) = parse_estimate_stdout(&text) {
                estimated_time = Some(json!(secs));
            }
        }
    }

    let mut metadata = Map::new();
    if let Some(et) = estimated_time {
        metadata.insert("estimated_time".into(), et);
    }
    Ok(json!({
        "version": 1,
        "gcode": output_name,
        "metadata": metadata,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_data_dir_from_work_dir() {
        let data = infer_data_dir(None, Path::new("/var/lib/printer_data/.orrery-work/tool-12-0")).unwrap();
        assert_eq!(data, PathBuf::from("/var/lib/printer_data"));
    }

    #[test]
    fn parses_estimate_stdout_seconds() {
        let sample = "Sequences:\n  Run 0:\n    Minimal time: 1h29m9.948s (5349.947s)\n";
        assert_eq!(parse_estimate_stdout(sample), Some(5349.947));
    }

    #[test]
    fn rejects_invalid_platform_and_resolves_relative_config_under_data_config() {
        let dir = tempfile::tempdir().unwrap();
        let cli_bad = Cli::parse_from(["orrery-processor-estimator", "--platform", "bogus", "in.gcode", "work"]);
        assert!(resolve_estimator(&cli_bad, dir.path()).is_err());

        let cli_cfg = Cli::parse_from(["orrery-processor-estimator", "--config-file", "custom.json", "in.gcode", "work"]);
        assert_eq!(resolve_config_file(&cli_cfg, dir.path()).unwrap(), dir.path().join("config/custom.json"));
    }

    #[test]
    fn falls_back_to_estimate_stdout_for_plain_gcode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let cfg_dir = data.join("config");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(cfg_dir.join("est.json"), "{}").unwrap();

        let mock = dir.path().join("mock_est");
        fs::write(
            &mock,
            "#!/bin/sh\nset -e\nif [ \"$3\" = \"post-process\" ]; then\n  echo '; Processed by klipper_estimator v3.7.3' >> \"$4\"\nelif [ \"$3\" = \"estimate\" ]; then\n  echo 'Minimal time: 0h1m2.5s (62.5s)'\nfi\n",
        )
        .unwrap();
        fs::set_permissions(&mock, fs::Permissions::from_mode(0o755)).unwrap();

        let input = dir.path().join("plain.gcode");
        fs::write(&input, "G28\nG1 X10\n").unwrap();
        let work = data.join(".orrery-work/tool-1-0");
        let cli = Cli::parse_from([
            "orrery-processor-estimator",
            "--estimator",
            mock.to_str().unwrap(),
            "--config-file",
            "est.json",
            input.to_str().unwrap(),
            work.to_str().unwrap(),
        ]);
        let out = run_to_value(&cli).unwrap();
        assert_eq!(out["version"], json!(1));
        assert_eq!(out["gcode"], json!("output.gcode"));
        assert_eq!(out["metadata"]["estimated_time"], json!(62.5));
        assert!(!fs::read_to_string(&input).unwrap().contains("klipper_estimator"));
        assert!(fs::read_to_string(work.join("output.gcode")).unwrap().contains("klipper_estimator"));
    }

    #[test]
    fn sanitizes_and_caps_estimator_stderr_on_failure() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let cfg_dir = data.join("config");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(cfg_dir.join("est.json"), "{}").unwrap();

        let mock = dir.path().join("mock_est_panic");
        fs::write(
            &mock,
            "#!/bin/sh\nprintf '\\0\\0\\0\\0'\nhead -c 4096 /dev/zero\nprintf 'panic: '%s'\\n' \"$(printf 'x%.0s' $(seq 1 1000))\" >&2\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&mock, fs::Permissions::from_mode(0o755)).unwrap();

        let input = dir.path().join("broken.gcode");
        fs::write(&input, "G28\n").unwrap();
        let work = data.join(".orrery-work/tool-1-1");
        let cli = Cli::parse_from([
            "orrery-processor-estimator",
            "--estimator",
            mock.to_str().unwrap(),
            "--config-file",
            "est.json",
            input.to_str().unwrap(),
            work.to_str().unwrap(),
        ]);
        let err = run_to_value(&cli).unwrap_err().to_string();
        assert!(!err.contains('\0'));
        assert!(err.len() <= 512, "stderr error too long: {}", err.len());
        assert!(err.ends_with("... (truncated)"));
    }
}
