//! Moonraker `[moonraker_compat]` layer for `server.analysis.*`.
//!
//! Active only when `[moonraker_compat]` is enabled and `klipper_estimator` is configured
//! (via `[presets]`, `[analysis]`, or `[processor.klipper_estimator]`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::ReprocessOptions;
use crate::api::{ApiError, ApiResult, Request, RequestType, Transports, handler};
use crate::presets::{known_estimator_asset_for, parse_estimator_platform};
use crate::server::App;

const ESTIMATOR_PROCESSOR: &str = "klipper_estimator";
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);

pub fn is_active(app: &App) -> bool {
    app.compat.enabled && app.files.processors.get(ESTIMATOR_PROCESSOR).is_some()
}

pub fn register_endpoints(app: &Arc<App>) {
    if !is_active(app) {
        return;
    }
    let mut r = app.registry.write().expect("registry lock");
    r.register("/server/analysis/status", &[RequestType::Get], Transports::All, handler(status));
    r.register("/server/analysis/process", &[RequestType::Post], Transports::All, handler(process));
    r.register("/server/analysis/estimate", &[RequestType::Post], Transports::All, handler(estimate));
}

fn find_in_path(name: &Path) -> Option<PathBuf> {
    if name.components().count() > 1 {
        return name.is_file().then(|| name.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn resolve_config_path(cfg: &str, data_dir: &Path) -> PathBuf {
    let expanded = crate::expand_home(Path::new(cfg)).unwrap_or_else(|_| PathBuf::from(cfg));
    if expanded.is_relative() {
        let under_config = data_dir.join("config").join(&expanded);
        if under_config.is_file() || !expanded.is_file() {
            return under_config;
        }
    }
    expanded
}

struct EstimatorInfo {
    executable: Option<PathBuf>,
    config_path: PathBuf,
    using_default_config: bool,
}

fn config_flag_eq(arg: &str) -> Option<&str> {
    arg.strip_prefix("--config-file=")
        .or_else(|| arg.strip_prefix("--config_file="))
        .or_else(|| arg.strip_prefix("--estimator-config="))
}

fn inspect_estimator(app: &App) -> EstimatorInfo {
    let data_dir = &app.paths.data;
    let default_cfg = data_dir.join("tools/klipper_estimator/default_estimator_cfg.json");
    let Some(proc) = app.files.processors.get(ESTIMATOR_PROCESSOR) else {
        return EstimatorInfo { executable: None, config_path: default_cfg, using_default_config: true };
    };
    let cmd = proc.command_args().unwrap_or(&[]);
    let is_wrapper = cmd
        .first()
        .and_then(|p| Path::new(p).file_name())
        .is_some_and(|n| n == "orrery-processor-estimator");

    if !is_wrapper {
        let exe = cmd
            .first()
            .and_then(|p| crate::expand_home(Path::new(p)).ok())
            .and_then(|p| find_in_path(&p));
        let mut config_arg: Option<String> = None;
        let mut i = 1;
        while i < cmd.len() {
            if let Some(val) = config_flag_eq(&cmd[i]) {
                config_arg = Some(val.to_owned());
                break;
            }
            if matches!(cmd[i].as_str(), "--config-file" | "--config_file" | "--estimator-config")
                && let Some(val) = cmd.get(i + 1)
            {
                config_arg = Some(val.clone());
                break;
            }
            i += 1;
        }
        let (config_path, using_default_config) = match config_arg {
            Some(c) => (resolve_config_path(&c, data_dir), false),
            None => (default_cfg, true),
        };
        return EstimatorInfo { executable: exe, config_path, using_default_config };
    }

    let mut platform = "auto".to_owned();
    let mut estimator_arg: Option<String> = None;
    let mut config_arg: Option<String> = None;
    let mut i = 1;
    while i < cmd.len() {
        match cmd[i].as_str() {
            "--platform" => {
                if let Some(v) = cmd.get(i + 1) {
                    platform = v.clone();
                    i += 1;
                }
            }
            "--estimator" => {
                if let Some(v) = cmd.get(i + 1) {
                    estimator_arg = Some(v.clone());
                    i += 1;
                }
            }
            "--config-file" | "--estimator-config" => {
                if let Some(v) = cmd.get(i + 1) {
                    config_arg = Some(v.clone());
                    i += 1;
                }
            }
            other => {
                if let Some(v) = config_flag_eq(other) {
                    config_arg = Some(v.to_owned());
                }
            }
        }
        i += 1;
    }

    let executable = if let Some(est) = estimator_arg {
        crate::expand_home(Path::new(&est)).ok().and_then(|p| find_in_path(&p))
    } else {
        let asset = parse_estimator_platform(&platform)
            .ok()
            .flatten()
            .or_else(|| known_estimator_asset_for(std::env::consts::OS, std::env::consts::ARCH));
        let bundled = asset.map(|a| data_dir.join("tools/klipper_estimator").join(a)).filter(|p| p.is_file());
        bundled.or_else(|| find_in_path(Path::new("klipper_estimator")))
    };

    let (config_path, using_default_config) = match config_arg {
        Some(c) => (resolve_config_path(&c, data_dir), false),
        None => (default_cfg, true),
    };

    EstimatorInfo { executable, config_path, using_default_config }
}

async fn read_estimator_version(executable: &Path) -> Option<String> {
    let mut cmd = tokio::process::Command::new(executable);
    cmd.arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let out = tokio::time::timeout(VERSION_TIMEOUT, cmd.output()).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if text.is_empty() { None } else { Some(text) }
}

async fn status(app: Arc<App>, _req: Request) -> ApiResult {
    let info = inspect_estimator(&app);
    let estimator_config_exists = info.config_path.is_file();
    let estimator_version = match &info.executable {
        Some(exe) => read_estimator_version(exe).await,
        None => None,
    };
    let estimator_executable = info.executable.as_ref().map(|p| p.to_string_lossy().into_owned());
    let estimator_ready = estimator_executable.is_some() && estimator_config_exists;
    Ok(json!({
        "estimator_executable": estimator_executable,
        "estimator_ready": estimator_ready,
        "estimator_version": estimator_version,
        "estimator_config_exists": estimator_config_exists,
        "using_default_config": info.using_default_config,
    }))
}

fn build_command_override(app: &App, estimator_config: Option<&str>) -> HashMap<String, Vec<String>> {
    let mut overrides = HashMap::new();
    let Some(cfg) = estimator_config else { return overrides };
    let Some(proc) = app.files.processors.get(ESTIMATOR_PROCESSOR) else { return overrides };
    let Some(base_cmd) = proc.command_args() else { return overrides };
    let mut new_cmd = Vec::with_capacity(base_cmd.len() + 2);
    let mut i = 0;
    while i < base_cmd.len() {
        if i > 0 {
            if config_flag_eq(&base_cmd[i]).is_some() {
                i += 1;
                continue;
            }
            if matches!(base_cmd[i].as_str(), "--config-file" | "--config_file" | "--estimator-config") {
                i += 2;
                continue;
            }
        }
        new_cmd.push(base_cmd[i].clone());
        i += 1;
    }
    new_cmd.push("--config-file".to_owned());
    new_cmd.push(cfg.to_owned());
    overrides.insert(ESTIMATOR_PROCESSOR.to_owned(), new_cmd);
    overrides
}

async fn run_analysis(app: Arc<App>, req: Request, default_force: bool) -> ApiResult {
    if !is_active(&app) {
        return Err(ApiError::not_found("Analysis is not enabled"));
    }
    let filename = req.args.str("filename")?;
    let force = req.args.opt_bool("force")?.unwrap_or(default_force);
    let estimator_config = if req.args.get("estimator_config").is_some_and(|v| !v.is_null()) {
        Some(req.args.str("estimator_config")?)
    } else {
        None
    };
    let rel = super::validate_gcode_file(&app, &filename)?;
    let command_overrides = build_command_override(&app, estimator_config.as_deref());
    let opts = ReprocessOptions {
        force,
        processors: Some(vec![ESTIMATOR_PROCESSOR.to_owned()]),
        command_overrides,
        explicit: true,
        for_print: false,
        defer_if_printing: false,
        track_active: false,
    };
    let md = super::reprocess_file_sync(&app, &rel, &opts).await?;
    Ok(Value::Object(md))
}

async fn process(app: Arc<App>, req: Request) -> ApiResult {
    run_analysis(app, req, false).await
}

async fn estimate(app: Arc<App>, req: Request) -> ApiResult {
    run_analysis(app, req, false).await
}
