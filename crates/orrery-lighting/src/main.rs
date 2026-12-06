//! orrery-lighting: lighting controller integration as an orrery agent
//! (docs/design/2026-11-22-led-controllers.md).
//!
//! Reads human-readable `[lighting.*]` sections (`controller`, `animation`, `scene`) from
//! `orrery.toml` (or `--config`), applies sparse scenes to stock WLED controllers over IP
//! (`POST /json/state`, RAM only), reacts to explicit `scene.on` printer-state triggers, supports
//! `duration` + `next` auto-transition timers, exposes `lighting_scene` / `lighting_cancel_timer`
//! for Klipper macros, and provides `preview` and `list-effects` CLI subcommands.

mod animation;
mod backend;
mod config;
mod font;
mod mdns;
mod state;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use orrery_agent::{Agent, AgentBuilder, MethodError};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use animation::{RenderedFrame, evaluate_applied, evaluate_applied_at, evaluate_bar_at_percent};
use backend::klipper::{bind_klipper_segments, fetch_led_count, render_klipper_updates, send_led_updates};
use backend::wled::{
    BoundSegment, WledCapabilities, WledClient, bind_segments, build_delta_state, build_deploy_state,
    build_segment_brightness_state, frame_uses_pixel_buffer, preset_matches_tag, preset_tag, quantize_frames,
    transition_to_deciseconds, zero_segment_brightness,
};
use config::{
    AnimationKind, AppliedAnimation, BackendKind, ControllerConfig, ControllerEndpoint, ControllerPreset,
    DEFAULT_BRIGHTNESS, DEFAULT_TRANSITION_SECS, LightingConfig, MIN_THROUGH_BLANK_TRANSITION_SECS, MaxTemp, Target,
    Trigger, parse_toml_file,
};
use state::{PrinterStatus, SensorReading, apply_scene_to_targets, matching_auto_scene};

const NAME: &str = "lighting";
/// Minimum time between live HTTP updates to a controller (at most 2 Hz).
const MIN_UPDATE_INTERVAL: Duration = Duration::from_millis(500);
/// Initial reconnect backoff when a controller is unreachable.
const INITIAL_RETRY_DELAY: Duration = Duration::from_secs(1);
/// Maximum reconnect backoff when a controller stays unreachable.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Lighting controller integration as an orrery agent. orrery starts it when `[lighting.*]` is
/// configured.
#[derive(clap::Parser)]
#[command(version = orrery_build::LONG_VERSION)]
struct Cli {
    /// Read lighting configuration from a standalone TOML file instead of orrery's config.
    #[arg(long)]
    config: Option<PathBuf>,
    /// The unix socket to reach orrery at, for tests. orrery gives its agents their socket.
    socket: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Preview a scene or reusable animation directly on a WLED controller (no Orrery needed).
    Preview {
        /// Path to a TOML config containing `[lighting.*]` (or `[controller.*]`, `[scene.*]`).
        #[arg(long)]
        config: PathBuf,
        /// Scene name to preview.
        #[arg(long, conflicts_with = "animation")]
        scene: Option<String>,
        /// Reusable animation name to preview on `--controller` (or the sole configured controller).
        #[arg(long, conflicts_with = "scene")]
        animation: Option<String>,
        /// Controller (or `<controller>.<segment>`) target when previewing `--animation`.
        #[arg(long)]
        controller: Option<String>,
        /// Pin progress/thermometer bars to a specific percentage (0..=100). If omitted, sweeps
        /// 0% -> 100% over `--duration`.
        #[arg(long)]
        percent: Option<u8>,
        /// Sweep duration in seconds for bar animations (default: 5).
        #[arg(long, default_value_t = 5.0)]
        duration: f64,
    },
    /// List available WLED effects and palettes reported by a controller.
    ListEffects {
        /// Controller IP address (optionally `ip:port`).
        #[arg(long)]
        host: String,
    },
}

#[derive(Default)]
struct WarningStore {
    config: Vec<String>,
    klippy: Vec<String>,
    controllers: BTreeMap<String, Vec<String>>,
    last_sent: Option<Vec<String>>,
}

impl WarningStore {
    fn all(&self) -> Vec<String> {
        let mut out = Vec::new();
        out.extend(self.config.iter().cloned());
        out.extend(self.klippy.iter().cloned());
        for list in self.controllers.values() {
            out.extend(list.iter().cloned());
        }
        out
    }
}

struct PendingTimer {
    id: u64,
    scene: String,
    cancel_on_change: bool,
    handle: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
struct SceneRuntime {
    last_auto_scene: Option<String>,
    last_entered_scene: Option<String>,
    next_timer_id: u64,
    pending_timer: Option<PendingTimer>,
}

struct Lighting {
    config_file: Option<PathBuf>,
    config: OnceLock<LightingConfig>,
    agent: Mutex<Option<Agent>>,
    status: watch::Sender<PrinterStatus>,
    targets: watch::Sender<BTreeMap<Target, AppliedAnimation>>,
    scene_runtime: Mutex<SceneRuntime>,
    homing_hold_seq: AtomicU64,
    warnings: Mutex<WarningStore>,
}

impl Lighting {
    fn new(config_file: Option<PathBuf>) -> Self {
        Self {
            config_file,
            config: OnceLock::new(),
            agent: Mutex::new(None),
            status: watch::Sender::new(PrinterStatus::default()),
            targets: watch::Sender::new(BTreeMap::new()),
            scene_runtime: Mutex::new(SceneRuntime::default()),
            homing_hold_seq: AtomicU64::new(0),
            warnings: Mutex::new(WarningStore::default()),
        }
    }

    fn agent(&self) -> Option<Agent> {
        self.agent.lock().expect("agent lock").clone()
    }

    fn config(&self) -> Option<&LightingConfig> {
        self.config.get()
    }

    async fn sync_warnings(&self, force: bool) {
        let to_send = {
            let mut store = self.warnings.lock().expect("warnings lock");
            let current = store.all();
            if !force && store.last_sent.as_ref() == Some(&current) {
                return;
            }
            store.last_sent = Some(current.clone());
            current
        };
        if let Some(agent) = self.agent()
            && let Err(e) = agent.set_warnings(&to_send).await
        {
            tracing::debug!("Can't send lighting warnings to orrery: {e}");
        }
    }

    async fn set_klippy_warnings(&self, warnings: Vec<String>) {
        self.warnings.lock().expect("warnings lock").klippy = warnings;
        self.sync_warnings(false).await;
    }

    async fn set_controller_warnings(&self, controller: &str, warnings: Vec<String>) {
        {
            let mut store = self.warnings.lock().expect("warnings lock");
            if warnings.is_empty() {
                store.controllers.remove(controller);
            } else {
                store.controllers.insert(controller.to_owned(), warnings);
            }
        }
        self.sync_warnings(false).await;
    }

    /// Runs each time the agent connects to orrery.
    async fn setup(self: &Arc<Self>, agent: Agent) -> Result<(), orrery_agent::Error> {
        *self.agent.lock().expect("agent lock") = Some(agent.clone());

        if self.config.get().is_none() {
            let (cfg, warnings) = self.load_config(&agent).await?;
            for w in &warnings {
                tracing::warn!("{w}");
            }
            self.warnings.lock().expect("warnings lock").config = warnings;
            let _ = self.config.set(cfg);
            self.spawn_workers();
        }
        self.sync_warnings(true).await;

        for (path, methods) in [("status", &["GET"][..]), ("set_scene", &["POST"][..]), ("cancel_timer", &["POST"][..])]
        {
            match agent.register_endpoint(path, methods).await {
                Ok(()) => {}
                Err(orrery_agent::Error::Rpc { code: -32601, .. }) => {
                    tracing::debug!("Server does not support HTTP agent endpoints; skipping /agent/lighting/{path}");
                }
                Err(e) => return Err(e),
            }
        }
        agent.register_remote_method("lighting_scene").await?;
        agent.register_remote_method("lighting_cancel_timer").await?;

        // Subscribe to notifications before querying server.info so no notify_klippy_ready race is
        // missed.
        let mut notifications = agent.notifications();
        let l = self.clone();
        let a = agent.clone();
        tokio::spawn(async move {
            loop {
                let n = tokio::select! {
                    n = notifications.recv() => n,
                    () = a.closed() => break,
                };
                let n = match n {
                    Ok(n) => n,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!("Lighting notification receiver lagged by {skipped} messages");
                        continue;
                    }
                    Err(_) => break,
                };
                match n.method.as_str() {
                    "notify_status_update" => {
                        if let Some(status) = n.params.get(0) {
                            l.apply_status_update(status);
                        }
                    }
                    "notify_klippy_ready" => {
                        let l = l.clone();
                        tokio::spawn(async move { l.subscribe_printer().await });
                    }
                    "notify_klippy_shutdown" => {
                        tracing::info!("Klippy shutdown — updating lighting state");
                        l.status.send_modify(|s| {
                            s.klippy_connected = true;
                            s.klippy_shutdown = true;
                            s.readings.clear();
                        });
                        l.maybe_apply_auto_scene();
                    }
                    "notify_klippy_disconnected" => {
                        tracing::info!("Klippy disconnected — clearing printer state");
                        l.clear_printer_state();
                        let l = l.clone();
                        tokio::spawn(async move { l.set_klippy_warnings(Vec::new()).await });
                    }
                    _ => {}
                }
            }
        });

        let info = agent.call("server.info", Value::Null).await?;
        if info["klippy_state"] == "ready" {
            self.subscribe_printer().await;
        } else {
            self.clear_printer_state();
        }
        Ok(())
    }

    async fn load_config(&self, agent: &Agent) -> Result<(LightingConfig, Vec<String>), orrery_agent::Error> {
        if let Some(path) = &self.config_file {
            match read_config_file(path) {
                Ok(parsed) => return Ok(parsed),
                Err(msg) => return Ok((LightingConfig::default(), vec![msg])),
            }
        }
        let controllers = match agent.config(Some("lighting controller")).await {
            Ok(c) => c,
            Err(orrery_agent::Error::Rpc { code: -32601, .. }) => {
                tracing::error!(
                    "Server does not support orrery.agent.config; pass --config <path> when connecting to Moonraker"
                );
                return Ok((LightingConfig::default(), vec!["missing --config for Moonraker".into()]));
            }
            Err(e) => return Err(e),
        };
        let animations = agent.config(Some("lighting animation")).await?;
        let scenes = agent.config(Some("lighting scene")).await?;
        Ok(config::parse_sections(controllers.as_ref(), animations.as_ref(), scenes.as_ref()))
    }

    fn spawn_workers(self: &Arc<Self>) {
        let Some(cfg) = self.config() else { return };
        for controller in cfg.controllers.values() {
            let used_by_scene =
                cfg.scenes.values().any(|s| s.bindings.iter().any(|b| b.target.controller == controller.name));
            if !used_by_scene {
                tracing::info!("Lighting controller {}: no scenes target it, skipping", controller.name);
                continue;
            }
            let lighting = self.clone();
            let controller = controller.clone();
            tokio::spawn(async move {
                lighting.run_controller(controller).await;
            });
        }
    }

    /// Queries Klipper's available heaters/sensors, validates configured names, subscribes to
    /// configured heaters plus printer state objects, and seeds initial readings.
    async fn subscribe_printer(self: &Arc<Self>) {
        let Some(agent) = self.agent() else { return };
        let Some(cfg) = self.config() else { return };
        let heaters = configured_heaters(cfg);
        let subscribe_all_heaters = subscribes_all_heaters(cfg);

        self.status.send_modify(|s| {
            s.klippy_connected = true;
            s.klippy_shutdown = false;
        });

        let mut warnings = Vec::new();
        let mut available_heaters: Option<BTreeSet<String>> = None;
        let mut available_all: Option<BTreeSet<String>> = None;

        if (!heaters.is_empty() || subscribe_all_heaters)
            && let Ok(reply) = agent
                .call(
                    "printer.objects.query",
                    json!({"objects": {"heaters": ["available_heaters", "available_sensors", "available_monitors"]}}),
                )
                .await
            && let Some(h) = reply["status"].get("heaters").and_then(Value::as_object)
        {
            let h_set = string_set(h.get("available_heaters"));
            let mut all = h_set.clone();
            all.extend(string_set(h.get("available_sensors")));
            all.extend(string_set(h.get("available_monitors")));
            if !all.is_empty() {
                available_heaters = Some(h_set);
                available_all = Some(all);
            }
        }

        let mut objects = Map::new();
        for (heater_name, needs_target) in &heaters {
            if let Some(all) = &available_all
                && !all.contains(heater_name)
            {
                warnings.push(format!("Lighting: Klipper has no heater or temperature sensor {heater_name:?}"));
                continue;
            }
            let is_heater = available_heaters.as_ref().is_none_or(|h| h.contains(heater_name));
            if *needs_target && !is_heater {
                warnings.push(format!(
                    "Lighting: {heater_name:?} is a passive temperature sensor and has no target temperature (set a fixed max_temp instead of \"target\")"
                ));
            }
            let fields = if is_heater { json!(["temperature", "target"]) } else { json!(["temperature"]) };
            objects.insert(heater_name.clone(), fields);
        }
        if subscribe_all_heaters && let Some(all_heaters) = &available_heaters {
            for heater_name in all_heaters {
                objects.entry(heater_name.clone()).or_insert_with(|| json!(["temperature", "target"]));
            }
        }

        if needs_printer_state_objects(cfg) {
            objects
                .insert("print_stats".into(), json!(["state", "filename", "print_duration", "total_duration", "info"]));
            objects.insert("idle_timeout".into(), json!(["state"]));
            objects.insert("display_status".into(), json!(["progress"]));
            objects.insert("pause_resume".into(), json!(["is_paused"]));
            objects.insert("webhooks".into(), json!(["state"]));
            objects.insert("toolhead".into(), json!(["homed_axes"]));
            objects.insert("orrery".into(), json!(["homing", "homing_axes", "display_activity"]));
        }

        for w in &warnings {
            tracing::warn!("{w}");
        }
        self.set_klippy_warnings(warnings).await;

        if objects.is_empty() {
            self.maybe_apply_auto_scene();
            return;
        }
        match agent.call("printer.objects.subscribe", json!({"objects": objects})).await {
            Ok(reply) => {
                if let Some(status) = reply.get("status") {
                    self.seed_status(status);
                }
                self.maybe_apply_auto_scene();
            }
            Err(e) => tracing::warn!("Can't subscribe to Klipper objects for lighting: {e}"),
        }
    }

    fn seed_status(self: &Arc<Self>, status: &Value) {
        let Some(map) = status.as_object() else { return };
        let Some(cfg) = self.config() else { return };
        let watched = configured_heaters(cfg);
        let mut metadata_filename = None;
        self.status.send_if_modified(|st| {
            let before = st.clone();
            for (name, val) in map {
                if watched.contains_key(name) && !st.readings.contains_key(name) {
                    if let Some(obj) = val.as_object()
                        && let Some(temperature) = obj.get("temperature").and_then(Value::as_f64)
                    {
                        let target = obj.get("target").and_then(Value::as_f64);
                        st.readings.insert(name.clone(), SensorReading { temperature, target });
                    }
                    continue;
                }
                apply_printer_object(st, name, val, false);
            }
            if st.filename != before.filename {
                metadata_filename = st.filename.clone();
            }
            *st != before
        });
        if let Some(filename) = metadata_filename {
            let l = Arc::clone(self);
            tokio::spawn(async move { l.fetch_file_metadata(filename).await });
        }
    }

    fn apply_status_update(self: &Arc<Self>, status: &Value) {
        let Some(map) = status.as_object() else { return };
        let Some(cfg) = self.config() else { return };
        let watched = configured_heaters(cfg);
        let mut display_activity_fired = false;
        let mut metadata_filename = None;
        let mut schedule_homing_hold = false;
        let modified = self.status.send_if_modified(|st| {
            let before = st.clone();
            for (name, val) in map {
                if watched.contains_key(name) {
                    let Some(obj) = val.as_object() else { continue };
                    let temp = obj.get("temperature").and_then(Value::as_f64);
                    let target = obj.get("target").and_then(Value::as_f64);
                    match st.readings.get_mut(name) {
                        Some(existing) => {
                            if let Some(t) = temp {
                                existing.temperature = t;
                            }
                            if obj.contains_key("target") {
                                existing.target = target;
                            }
                        }
                        None => {
                            if let Some(t) = temp {
                                st.readings.insert(name.clone(), SensorReading { temperature: t, target });
                            }
                        }
                    }
                    continue;
                }
                apply_printer_object(st, name, val, true);
            }
            if st.homing {
                if st.homing_hold {
                    st.homing_hold = false;
                }
                self.homing_hold_seq.fetch_add(1, Ordering::Relaxed);
            } else if before.homing && !st.homing {
                st.homing_hold = true;
                schedule_homing_hold = true;
            }
            if st.filename != before.filename {
                metadata_filename = st.filename.clone();
            }
            display_activity_fired = st.display_activity_seq != before.display_activity_seq;
            *st != before
        });
        if schedule_homing_hold {
            let seq = self.homing_hold_seq.fetch_add(1, Ordering::Relaxed) + 1;
            let l = Arc::clone(self);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(500)).await;
                if l.homing_hold_seq.load(Ordering::Relaxed) != seq {
                    return;
                }
                let changed = l.status.send_if_modified(|st| {
                    if st.homing_hold && !st.homing {
                        st.homing_hold = false;
                        true
                    } else {
                        false
                    }
                });
                if changed {
                    l.maybe_apply_auto_scene();
                }
            });
        }
        if let Some(filename) = metadata_filename {
            let l = Arc::clone(self);
            tokio::spawn(async move { l.fetch_file_metadata(filename).await });
        }
        if modified {
            self.maybe_apply_auto_scene();
        }
        if display_activity_fired
            && let Some(scene) = cfg
                .scenes
                .values()
                .filter(|s| s.on.iter().any(|t| matches!(t, Trigger::DisplayActivity)))
                .max_by(|a, b| a.priority.cmp(&b.priority).then_with(|| b.name.cmp(&a.name)))
        {
            let _ = self.enter_scene(&scene.name);
        }
    }

    async fn fetch_file_metadata(self: Arc<Self>, filename: String) {
        let Some(agent) = self.agent() else { return };
        match agent.call("server.files.metadata", json!({ "filename": filename })).await {
            Ok(meta) => {
                let estimated_time = meta.get("estimated_time").and_then(Value::as_f64).filter(|t| *t > 0.0);
                let layer_count = meta.get("layer_count").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok());
                self.status.send_if_modified(|st| {
                    if st.filename.as_deref() != Some(filename.as_str()) {
                        return false;
                    }
                    let before = st.clone();
                    st.estimated_time = estimated_time;
                    st.metadata_layers = layer_count;
                    *st != before
                });
            }
            Err(e) => tracing::debug!("Could not fetch file metadata for {filename:?}: {e}"),
        }
    }

    fn clear_printer_state(self: &Arc<Self>) {
        self.status.send_if_modified(|st| {
            let before = st.clone();
            st.clear_klippy();
            *st != before
        });
        self.maybe_apply_auto_scene();
    }

    fn maybe_apply_auto_scene(self: &Arc<Self>) {
        let Some(cfg) = self.config() else { return };
        let next_name = {
            let st = self.status.borrow();
            matching_auto_scene(cfg, &st).map(|s| s.name.clone())
        };
        let should_apply = {
            let mut rt = self.scene_runtime.lock().expect("scene runtime lock");
            if rt.last_auto_scene == next_name {
                None
            } else {
                rt.last_auto_scene = next_name.clone();
                next_name
            }
        };
        if let Some(scene_name) = should_apply {
            let _ = self.enter_scene(&scene_name);
        }
    }

    fn enter_scene(self: &Arc<Self>, scene_name: &str) -> Result<Value, MethodError> {
        let Some(cfg) = self.config() else {
            return Err(MethodError::new(503, "lighting configuration not loaded"));
        };
        let key = scene_name.trim().to_ascii_lowercase();
        let Some(scene) = cfg.scenes.get(&key) else {
            return Err(MethodError::invalid_params(format!("unknown lighting scene {scene_name:?}")));
        };

        self.targets.send_modify(|targets| {
            apply_scene_to_targets(targets, scene, &cfg.controllers);
        });

        {
            let mut rt = self.scene_runtime.lock().expect("scene runtime lock");
            rt.last_entered_scene = Some(scene.name.clone());
            if let Some(existing) = rt.pending_timer.as_ref()
                && existing.cancel_on_change
                && let Some(old) = rt.pending_timer.take()
            {
                old.handle.abort();
            }
            if let Some(secs) = scene.duration_secs {
                // Replace any previous timer (even a persistent one if the same scene re-arms it).
                if let Some(old) = rt.pending_timer.take() {
                    old.handle.abort();
                }
                rt.next_timer_id += 1;
                let timer_id = rt.next_timer_id;
                let next_scene = scene.next.clone();
                let cancel_on_change = scene.cancel_on_change;
                let source_scene = scene.name.clone();
                let timer_scene = source_scene.clone();
                let l = self.clone();
                let handle = tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                    let is_current = {
                        let mut rt = l.scene_runtime.lock().expect("scene runtime lock");
                        if rt.pending_timer.as_ref().is_some_and(|t| t.id == timer_id) {
                            rt.pending_timer = None;
                            true
                        } else {
                            false
                        }
                    };
                    if !is_current {
                        return;
                    }
                    if let Some(target_scene) = next_scene {
                        tracing::info!("Scene {timer_scene} timer expired -> entering {target_scene}");
                        let _ = l.enter_scene(&target_scene);
                    } else if let Some(cfg) = l.config() {
                        let auto_scene = {
                            let st = l.status.borrow();
                            matching_auto_scene(cfg, &st).map(|s| s.name.clone())
                        };
                        if let Some(target_scene) = auto_scene {
                            tracing::info!("Scene {timer_scene} timer expired -> returning to {target_scene}");
                            let _ = l.enter_scene(&target_scene);
                        }
                    }
                });
                rt.pending_timer = Some(PendingTimer { id: timer_id, scene: source_scene, cancel_on_change, handle });
            }
        }

        tracing::info!("Entered lighting scene {}", scene.name);
        Ok(self.status_json())
    }

    fn cancel_timer(&self) -> Value {
        let mut rt = self.scene_runtime.lock().expect("scene runtime lock");
        if let Some(old) = rt.pending_timer.take() {
            old.handle.abort();
            tracing::info!("Cancelled lighting timer from scene {}", old.scene);
        }
        drop(rt);
        self.status_json()
    }

    fn status_json(&self) -> Value {
        let st = self.status.borrow();
        let rt = self.scene_runtime.lock().expect("scene runtime lock");
        let targets = self.targets.borrow();
        let mut applied = Map::new();
        for (target, anim) in targets.iter() {
            let key = match &target.segment {
                Some(seg) => format!("{}.{seg}", target.controller),
                None => target.controller.clone(),
            };
            applied.insert(key, json!({"animation": anim.label, "brightness": anim.brightness}));
        }
        json!({
            "klippy_connected": st.klippy_connected,
            "klippy_shutdown": st.klippy_shutdown,
            "print_state": st.print_state,
            "idle_state": st.idle_state,
            "progress": st.progress,
            "active_triggers": st.active_trigger_names(),
            "last_auto_scene": rt.last_auto_scene,
            "last_entered_scene": rt.last_entered_scene,
            "pending_timer_scene": rt.pending_timer.as_ref().map(|t| t.scene.clone()),
            "applied_targets": applied,
        })
    }

    /// Independent worker task for one controller: deploys on connect/reconnect, switches
    /// layouts when scenes update targets, rate-limits live updates to at most 2 Hz, and retries
    /// with backoff when unreachable.
    async fn run_controller(self: Arc<Self>, controller: ControllerConfig) {
        match controller.backend.clone() {
            BackendKind::Wled { endpoint, preset, .. } => {
                self.run_wled_controller(controller, endpoint, preset).await;
            }
            BackendKind::Klipper { device } => {
                self.run_klipper_controller(controller, device).await;
            }
        }
    }

    async fn run_wled_controller(
        self: &Arc<Self>,
        controller: ControllerConfig,
        endpoint: ControllerEndpoint,
        preset: Option<ControllerPreset>,
    ) {
        let mut status_rx = self.status.subscribe();
        let mut targets_rx = self.targets.subscribe();
        let mut retry_delay = INITIAL_RETRY_DELAY;
        let mut last_error: Option<String> = None;

        loop {
            let client = match mdns::resolve_base_url(&endpoint).await.and_then(WledClient::from_base_url) {
                Ok(c) => c,
                Err(e) => {
                    let msg = format!("Lighting controller {}: {e}", controller.name);
                    if last_error.as_deref() != Some(msg.as_str()) {
                        tracing::warn!("{msg}");
                        last_error = Some(msg.clone());
                        self.set_controller_warnings(&controller.name, vec![msg]).await;
                    }
                    tokio::time::sleep(retry_delay).await;
                    retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
                    continue;
                }
            };
            let initial_status = status_rx.borrow_and_update().clone();
            let initial_targets = targets_rx.borrow_and_update().clone();
            match self.deploy_wled(&client, &controller, preset.as_ref(), &initial_targets, &initial_status).await {
                Ok(deployed) => {
                    if last_error.is_some() {
                        tracing::info!(
                            "Lighting controller {} ({}) connected and deployed",
                            controller.name,
                            client.base_url()
                        );
                    }
                    last_error = None;
                    retry_delay = INITIAL_RETRY_DELAY;
                    self.set_controller_warnings(&controller.name, deployed.warnings.clone()).await;

                    if let Err(e) =
                        self.drive_wled(&client, &controller, deployed, &mut targets_rx, &mut status_rx).await
                    {
                        let msg = format!(
                            "Lighting controller {} ({}) update failed: {e}",
                            controller.name,
                            client.base_url()
                        );
                        tracing::warn!("{msg}");
                        last_error = Some(msg.clone());
                        self.set_controller_warnings(&controller.name, vec![msg]).await;
                    }
                }
                Err(e) => {
                    let msg =
                        format!("Lighting controller {} ({}) unreachable: {e}", controller.name, client.base_url());
                    if last_error.as_deref() != Some(msg.as_str()) {
                        tracing::warn!("{msg}");
                        last_error = Some(msg.clone());
                        self.set_controller_warnings(&controller.name, vec![msg]).await;
                    }
                }
            }
            tokio::time::sleep(retry_delay).await;
            retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
        }
    }

    async fn run_klipper_controller(self: &Arc<Self>, controller: ControllerConfig, device: String) {
        let mut status_rx = self.status.subscribe();
        let mut targets_rx = self.targets.subscribe();
        let mut retry_delay = INITIAL_RETRY_DELAY;
        let mut last_error: Option<String> = None;

        loop {
            if !status_rx.borrow().klippy_connected {
                if status_rx.changed().await.is_err() {
                    return;
                }
                continue;
            }
            let Some(agent) = self.agent() else {
                tokio::time::sleep(INITIAL_RETRY_DELAY).await;
                continue;
            };

            let led_count = match fetch_led_count(&agent, &device).await {
                Ok(c) => c,
                Err(e) => {
                    let msg = format!("Lighting controller {}: {e}", controller.name);
                    if last_error.as_deref() != Some(msg.as_str()) {
                        tracing::warn!("{msg}");
                        last_error = Some(msg.clone());
                        self.set_controller_warnings(&controller.name, vec![msg]).await;
                    }
                    tokio::time::sleep(retry_delay).await;
                    retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
                    continue;
                }
            };

            if last_error.is_some() {
                tracing::info!("Lighting controller {} ({device}, {led_count} LEDs) connected", controller.name);
            }
            last_error = None;
            retry_delay = INITIAL_RETRY_DELAY;

            let mut last_updates: Option<Vec<Value>> = None;
            let started_at = Instant::now();

            loop {
                let current_status = status_rx.borrow_and_update().clone();
                if !current_status.klippy_connected {
                    break;
                }
                let current_targets = targets_rx.borrow_and_update().clone();
                let ctrl_bindings: Vec<(&Target, &AppliedAnimation)> =
                    current_targets.iter().filter(|(t, _)| t.controller == controller.name).collect();
                let (bound, mut warnings) = bind_klipper_segments(&controller, &ctrl_bindings, led_count);
                let applied: Vec<AppliedAnimation> = ctrl_bindings.iter().map(|(_, a)| (*a).clone()).collect();
                let elapsed = started_at.elapsed().as_secs_f64();
                let blink_anim = applied.iter().find_map(|a| match &a.kind {
                    AnimationKind::Blink(b) => Some(b),
                    _ => None,
                });
                let (blink_phase_on, next_blink_delay) = match blink_anim {
                    Some(b) => blink_phase_and_delay(elapsed, b.period_secs, b.duty_cycle),
                    None => (true, Duration::from_secs(3600)),
                };

                let (updates, render_warnings) =
                    render_klipper_updates(&bound, &applied, &current_status, blink_phase_on);
                warnings.extend(render_warnings);
                self.set_controller_warnings(&controller.name, warnings).await;

                if last_updates.as_ref() != Some(&updates) {
                    if let Err(e) = send_led_updates(&agent, &device, &updates).await {
                        let msg = format!("Lighting controller {}: {e}", controller.name);
                        tracing::warn!("{msg}");
                        last_error = Some(msg.clone());
                        self.set_controller_warnings(&controller.name, vec![msg]).await;
                        break;
                    }
                    last_updates = Some(updates);
                }

                tokio::select! {
                    res = targets_rx.changed() => {
                        if res.is_err() {
                            return;
                        }
                    }
                    res = status_rx.changed() => {
                        if res.is_err() {
                            return;
                        }
                    }
                    _ = tokio::time::sleep(next_blink_delay), if blink_anim.is_some() => {}
                }
            }
            tokio::time::sleep(retry_delay).await;
            retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
        }
    }

    async fn deploy_wled(
        &self,
        client: &WledClient,
        controller: &ControllerConfig,
        preset: Option<&ControllerPreset>,
        targets: &BTreeMap<Target, AppliedAnimation>,
        status: &PrinterStatus,
    ) -> Result<Deployed, String> {
        let caps = client.fetch_capabilities().await?;
        let mut warnings = Vec::new();
        if let Some(preset) = preset {
            self.sync_controller_preset(client, controller, preset, &caps, &mut warnings).await?;
        }
        let ctrl_bindings: Vec<(&Target, &AppliedAnimation)> =
            targets.iter().filter(|(t, _)| t.controller == controller.name).collect();
        let (bound, bind_warnings) = bind_segments(controller, &ctrl_bindings, &caps.info);
        warnings.extend(bind_warnings);
        let applied_list: Vec<AppliedAnimation> = ctrl_bindings.iter().map(|(_, a)| (*a).clone()).collect();
        let frames = evaluate_for_bound(&bound, &applied_list, status);
        let (payload, deploy_warnings) = build_deploy_state(&caps, &bound, &frames, 0);
        warnings.extend(deploy_warnings);
        for w in &warnings {
            tracing::warn!("{w}");
        }
        if !bound.is_empty() {
            client.post_state(&payload).await?;
        }
        tracing::info!(
            "Deployed {} segment(s) to WLED controller {} ({}, firmware {}, {} LEDs)",
            bound.len(),
            controller.name,
            client.base_url(),
            caps.info.ver.as_deref().unwrap_or("unknown"),
            caps.info.leds.count
        );
        Ok(Deployed { caps, bound, applied: applied_list, last_frames: frames, warnings })
    }

    async fn sync_controller_preset(
        &self,
        client: &WledClient,
        controller: &ControllerConfig,
        preset: &ControllerPreset,
        caps: &WledCapabilities,
        warnings: &mut Vec<String>,
    ) -> Result<(), String> {
        let Some(scene) = self.config().and_then(|cfg| cfg.scenes.get(&preset.scene)) else { return Ok(()) };
        let preset_bindings: Vec<(&Target, &AppliedAnimation)> = scene
            .bindings
            .iter()
            .filter(|b| b.target.controller == controller.name)
            .map(|b| (&b.target, &b.applied))
            .collect();
        if preset_bindings.is_empty() {
            return Ok(());
        }
        let (bound, bind_warnings) = bind_segments(controller, &preset_bindings, &caps.info);
        warnings.extend(bind_warnings);
        if bound.is_empty() {
            return Ok(());
        }
        let applied_list: Vec<AppliedAnimation> = preset_bindings.iter().map(|(_, a)| (*a).clone()).collect();
        let frames = evaluate_for_bound(&bound, &applied_list, &PrinterStatus::default());
        let (mut payload, deploy_warnings) = build_deploy_state(caps, &bound, &frames, 0);
        warnings.extend(deploy_warnings);

        let tag = preset_tag(&payload);
        let presets = client.fetch_presets().await?;
        if !preset_matches_tag(&presets, preset.slot, &tag) {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("psave".into(), json!(preset.slot));
                obj.insert("n".into(), json!(tag));
            }
            client.post_state(&payload).await?;
            tracing::info!(
                "Saved WLED preset {} ({}) on controller {} ({tag})",
                preset.slot,
                preset.scene,
                controller.name
            );
            // Give ESP8266/ESP32 LittleFS a moment to finish flushing /presets.json before the
            // immediate live state deploy so WLED doesn't reply with 503 Service Unavailable.
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        if preset.autoboot && caps.info.leds.bootps != Some(u16::from(preset.slot)) {
            client.post_cfg(&json!({"def": {"ps": preset.slot}})).await?;
            tracing::info!("Configured WLED controller {} to autoboot preset {}", controller.name, preset.slot);
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Ok(())
    }

    async fn drive_wled(
        &self,
        client: &WledClient,
        controller: &ControllerConfig,
        mut deployed: Deployed,
        targets_rx: &mut watch::Receiver<BTreeMap<Target, AppliedAnimation>>,
        status_rx: &mut watch::Receiver<PrinterStatus>,
    ) -> Result<(), String> {
        let start_time = Instant::now();
        let mut last_send = Instant::now();
        loop {
            let elapsed = start_time.elapsed().as_secs_f64();
            let next_tick = deployed
                .applied
                .iter()
                .filter_map(|a| match &a.kind {
                    AnimationKind::Icon(ic) => ic.period_secs.map(|p| blink_phase_and_delay(elapsed, p, 50).1),
                    AnimationKind::HomingAxes(ha) if !status_rx.borrow().homing_axes.is_empty() => {
                        Some(blink_phase_and_delay(elapsed, ha.period_secs, 50).1)
                    }
                    _ => None,
                })
                .min();

            let targets_changed = tokio::select! {
                res = targets_rx.changed() => {
                    if res.is_err() {
                        return Ok(());
                    }
                    true
                }
                res = status_rx.changed() => {
                    if res.is_err() {
                        return Ok(());
                    }
                    false
                }
                () = async {
                    match next_tick {
                        Some(d) => tokio::time::sleep(d).await,
                        None => std::future::pending::<()>().await,
                    }
                } => false,
            };

            if !targets_changed {
                let since_send = last_send.elapsed();
                if since_send < MIN_UPDATE_INTERVAL {
                    tokio::time::sleep(MIN_UPDATE_INTERVAL - since_send).await;
                }
            }

            let current_targets = targets_rx.borrow_and_update().clone();
            let current_status = status_rx.borrow_and_update().clone();
            let ctrl_bindings: Vec<(&Target, &AppliedAnimation)> =
                current_targets.iter().filter(|(t, _)| t.controller == controller.name).collect();
            let (bound, mut warnings) = bind_segments(controller, &ctrl_bindings, &deployed.caps.info);
            let applied_list: Vec<AppliedAnimation> = ctrl_bindings.iter().map(|(_, a)| (*a).clone()).collect();
            let current_frames =
                evaluate_for_bound_at(&bound, &applied_list, &current_status, start_time.elapsed().as_secs_f64());

            if bound != deployed.bound || applied_list != deployed.applied {
                let prev_count = deployed.bound.len();
                let (mut payload, deploy_warnings) =
                    build_deploy_state(&deployed.caps, &bound, &current_frames, prev_count);
                warnings.extend(deploy_warnings);
                if !bound.is_empty() || prev_count > 0 {
                    let through_blank_secs = resolve_through_blank_secs(
                        &deployed.bound,
                        &deployed.last_frames,
                        &bound,
                        &applied_list,
                        &current_frames,
                    );
                    if !deployed.bound.is_empty()
                        && let Some(total_secs) = through_blank_secs
                    {
                        let half_secs = total_secs.max(MIN_THROUGH_BLANK_TRANSITION_SECS) / 2.0;
                        let half_ds = transition_to_deciseconds(half_secs).max(2);
                        let prev_is_preset =
                            deployed.last_frames.iter().any(|f| matches!(f, RenderedFrame::WledPreset { .. }));
                        let fade_out = if prev_is_preset {
                            json!({ "tt": half_ds, "bri": 0 })
                        } else {
                            build_segment_brightness_state(&deployed.bound, half_ds, true)
                        };
                        client.post_state(&fade_out).await?;
                        let interrupted = tokio::select! {
                            () = tokio::time::sleep(Duration::from_secs_f64(half_secs)) => false,
                            res = targets_rx.changed() => {
                                if res.is_err() {
                                    return Ok(());
                                }
                                true
                            }
                        };
                        if interrupted {
                            continue;
                        }
                        let next_is_preset =
                            current_frames.iter().any(|f| matches!(f, RenderedFrame::WledPreset { .. }));
                        if next_is_preset {
                            if let Some(obj) = payload.as_object_mut() {
                                obj.insert("tt".into(), json!(half_ds));
                            }
                            client.post_state(&payload).await?;
                        } else if !bound.is_empty() {
                            zero_segment_brightness(&mut payload);
                            client.post_state(&payload).await?;
                            let fade_in = build_segment_brightness_state(&bound, half_ds, false);
                            client.post_state(&fade_in).await?;
                        } else {
                            client.post_state(&payload).await?;
                        }
                    } else {
                        let had_pixel = deployed
                            .bound
                            .iter()
                            .zip(&deployed.last_frames)
                            .any(|(s, f)| frame_uses_pixel_buffer(s, f));
                        let has_effect = bound.iter().zip(&current_frames).any(|(s, f)| !frame_uses_pixel_buffer(s, f));
                        if had_pixel
                            && has_effect
                            && let Some(obj) = payload.as_object_mut()
                        {
                            obj.insert("tt".into(), json!(0));
                        }
                        tracing::debug!("Deploying scene update to WLED controller {}: {payload}", controller.name);
                        client.post_state(&payload).await?;
                    }
                    last_send = Instant::now();
                }
                deployed.bound = bound;
                deployed.applied = applied_list;
                deployed.last_frames = current_frames;
                self.set_controller_warnings(&controller.name, warnings).await;
                continue;
            }

            if let Some((delta, delta_warnings)) =
                build_delta_state(&deployed.caps, &deployed.bound, &deployed.last_frames, &current_frames)
            {
                warnings.extend(delta_warnings);
                tracing::debug!("Updating WLED controller {}: {delta}", controller.name);
                client.post_state(&delta).await?;
                deployed.last_frames = current_frames;
                last_send = Instant::now();
                self.set_controller_warnings(&controller.name, warnings).await;
            }
        }
    }
}

struct Deployed {
    caps: WledCapabilities,
    bound: Vec<BoundSegment>,
    applied: Vec<AppliedAnimation>,
    last_frames: Vec<RenderedFrame>,
    warnings: Vec<String>,
}

fn evaluate_for_bound(
    bound: &[BoundSegment],
    applied: &[AppliedAnimation],
    status: &PrinterStatus,
) -> Vec<RenderedFrame> {
    evaluate_for_bound_at(bound, applied, status, 0.0)
}

fn evaluate_for_bound_at(
    bound: &[BoundSegment],
    applied: &[AppliedAnimation],
    status: &PrinterStatus,
    elapsed_secs: f64,
) -> Vec<RenderedFrame> {
    let raw: Vec<RenderedFrame> = applied.iter().map(|a| evaluate_applied_at(a, status, elapsed_secs)).collect();
    quantize_frames(bound, &raw)
}

fn resolve_through_blank_secs(
    prev_bound: &[BoundSegment],
    prev_frames: &[RenderedFrame],
    next_bound: &[BoundSegment],
    next_applied: &[AppliedAnimation],
    next_frames: &[RenderedFrame],
) -> Option<f64> {
    if let Some(explicit_max) =
        next_applied.iter().filter(|a| a.through_blank == Some(true)).map(|a| a.transition_secs).reduce(f64::max)
    {
        return Some(explicit_max);
    }

    let layout_changed = prev_bound.len() != next_bound.len()
        || prev_bound.iter().zip(next_bound).any(|(a, b)| a.seg_id != b.seg_id || a.bounds != b.bounds);
    let has_pixel_frame = prev_bound.iter().zip(prev_frames).any(|(s, f)| frame_uses_pixel_buffer(s, f))
        || next_bound.iter().zip(next_frames).any(|(s, f)| frame_uses_pixel_buffer(s, f));
    let has_preset_transition = prev_frames.iter().any(|f| matches!(f, RenderedFrame::WledPreset { .. }))
        || next_frames.iter().any(|f| matches!(f, RenderedFrame::WledPreset { .. }));

    if !(layout_changed || has_pixel_frame || has_preset_transition) {
        return None;
    }

    next_applied
        .iter()
        .filter(|a| a.through_blank.is_none() && a.transition_secs >= MIN_THROUGH_BLANK_TRANSITION_SECS)
        .map(|a| a.transition_secs)
        .reduce(f64::max)
}

fn blink_phase_and_delay(elapsed_secs: f64, period_secs: f64, duty_cycle: u8) -> (bool, Duration) {
    if duty_cycle == 0 {
        return (false, Duration::from_secs(3600));
    }
    if duty_cycle >= 100 {
        return (true, Duration::from_secs(3600));
    }
    let period = period_secs.max(0.2);
    let on_dur = (period * (f64::from(duty_cycle) / 100.0)).clamp(0.05, period - 0.05);
    let pos = elapsed_secs % period;
    if pos < on_dur {
        (true, Duration::from_secs_f64((on_dur - pos).max(0.05)))
    } else {
        (false, Duration::from_secs_f64((period - pos).max(0.05)))
    }
}

fn apply_printer_object(st: &mut PrinterStatus, name: &str, val: &Value, is_live: bool) {
    let Some(obj) = val.as_object() else { return };
    match name {
        "print_stats" => {
            if let Some(state) = obj.get("state").and_then(Value::as_str) {
                st.print_state = Some(state.to_owned());
            }
            if let Some(val) = obj.get("filename") {
                let next = val.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
                if st.filename != next {
                    st.filename = next;
                    st.estimated_time = None;
                    st.metadata_layers = None;
                }
            }
            if let Some(d) = obj.get("print_duration").and_then(Value::as_f64) {
                st.print_duration = d.max(0.0);
            }
            if let Some(d) = obj.get("total_duration").and_then(Value::as_f64) {
                st.total_duration = d.max(0.0);
            }
            if let Some(info) = obj.get("info").and_then(Value::as_object) {
                if let Some(v) = info.get("current_layer") {
                    st.current_layer = v.as_u64().and_then(|n| u32::try_from(n).ok());
                }
                if let Some(v) = info.get("total_layer") {
                    st.total_layers = v.as_u64().and_then(|n| u32::try_from(n).ok());
                }
            }
        }
        "idle_timeout" => {
            if let Some(state) = obj.get("state").and_then(Value::as_str) {
                st.idle_state = Some(state.to_owned());
            }
        }
        "pause_resume" => {
            if let Some(paused) = obj.get("is_paused").and_then(Value::as_bool) {
                st.is_paused = paused;
            }
        }
        "display_status" => {
            if let Some(p) = obj.get("progress").and_then(Value::as_f64) {
                st.progress = p.clamp(0.0, 1.0);
            }
        }
        "webhooks" => {
            if let Some(state) = obj.get("state").and_then(Value::as_str) {
                st.klippy_shutdown = matches!(state, "shutdown" | "error");
            }
        }
        "toolhead" => {
            if let Some(axes) = obj.get("homed_axes").and_then(Value::as_str) {
                st.homed_axes = axes.to_ascii_lowercase();
            }
        }
        "orrery" => {
            if let Some(homing) = obj.get("homing").and_then(Value::as_bool) {
                st.homing = homing;
            }
            if let Some(axes) = obj.get("homing_axes").and_then(Value::as_array) {
                let mut parsed: Vec<char> = axes
                    .iter()
                    .filter_map(|v| v.as_str())
                    .filter_map(|s| s.chars().next())
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                parsed.sort_unstable();
                parsed.dedup();
                st.homing_axes = parsed;
            }
            if let Some(ts) = obj.get("display_activity").and_then(Value::as_f64)
                && ts > 0.0
                && st.display_activity != Some(ts)
            {
                st.display_activity = Some(ts);
                if is_live {
                    st.display_activity_seq += 1;
                }
            }
        }
        _ => {}
    }
}

/// Collects every configured Klipper heater/sensor name across all scenes and reusable
/// animations, and whether any uses `max_temp = "target"`.
fn configured_heaters(cfg: &LightingConfig) -> BTreeMap<String, bool> {
    let mut out = BTreeMap::new();
    {
        let mut record = |kind: &AnimationKind| {
            if let AnimationKind::Thermometer(t) = kind {
                let entry = out.entry(t.heater.clone()).or_insert(false);
                if matches!(t.max_temp, MaxTemp::Target) {
                    *entry = true;
                }
            }
        };
        for anim in cfg.animations.values() {
            record(&anim.kind);
        }
        for scene in cfg.scenes.values() {
            for binding in &scene.bindings {
                record(&binding.applied.kind);
            }
        }
    }
    for scene in cfg.scenes.values() {
        for trigger in &scene.on {
            if let Trigger::Heating(heaters) = trigger {
                for heater in heaters {
                    out.entry(heater.clone()).or_insert(false);
                }
            }
        }
    }
    out
}

fn subscribes_all_heaters(cfg: &LightingConfig) -> bool {
    cfg.scenes.values().any(|s| s.on.iter().any(|t| matches!(t, Trigger::Heating(heaters) if heaters.is_empty())))
}

fn needs_printer_state_objects(cfg: &LightingConfig) -> bool {
    let has_triggers = cfg.scenes.values().any(|s| !s.on.is_empty());
    let has_progress = cfg.animations.values().any(|a| matches!(a.kind, AnimationKind::Progress(_)))
        || cfg.scenes.values().any(|s| s.bindings.iter().any(|b| matches!(b.applied.kind, AnimationKind::Progress(_))));
    has_triggers || has_progress
}

fn string_set(value: Option<&Value>) -> BTreeSet<String> {
    value.and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_str().map(str::to_owned)).collect()
}

fn read_config_file(path: &Path) -> Result<(LightingConfig, Vec<String>), String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("Can't read lighting config {}: {e}", path.display()))?;
    parse_toml_file(&text).map_err(|e| format!("Lighting config {}: {e}", path.display()))
}

async fn run_list_effects(host: &str) -> Result<(), String> {
    use std::io::Write;
    let url = if host.starts_with("http://") || host.starts_with("https://") {
        host.trim_end_matches('/').to_owned()
    } else {
        let (name, port) = match host.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h, p.parse::<u16>().ok().filter(|&v| v > 0).unwrap_or(80)),
            _ => (host, 80),
        };
        if name.parse::<std::net::IpAddr>().is_ok() {
            format!("http://{host}")
        } else {
            let ip = mdns::resolve_hostname(name, port).await?;
            config::format_http_base_url(ip, port)
        }
    };
    let client = WledClient::from_base_url(url)?;
    let caps = client.fetch_capabilities().await?;
    let mut out = std::io::stdout().lock();
    let mut write_line = |line: String| -> Result<(), String> {
        match writeln!(out, "{line}") {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Err("broken_pipe".into()),
            Err(e) => Err(format!("stdout error: {e}")),
        }
    };
    if let Err(e) = (|| -> Result<(), String> {
        write_line(format!(
            "Controller: {} (WLED {}, {} LEDs, maxseg {})",
            caps.info.name.as_deref().unwrap_or("WLED"),
            caps.info.ver.as_deref().unwrap_or("unknown"),
            caps.info.leds.count,
            caps.info.leds.maxseg.map_or_else(|| "?".into(), |m| m.to_string())
        ))?;
        write_line(format!("\nEffects ({}):", caps.effects.len()))?;
        for (idx, name) in caps.effects.iter().enumerate() {
            write_line(format!("  {idx:3}: {name}"))?;
        }
        write_line(format!("\nPalettes ({}):", caps.palettes.len()))?;
        for (idx, name) in caps.palettes.iter().enumerate() {
            write_line(format!("  {idx:3}: {name}"))?;
        }
        Ok(())
    })() && e != "broken_pipe"
    {
        return Err(e);
    }
    Ok(())
}

async fn run_preview(
    path: &Path,
    scene: Option<&str>,
    animation: Option<&str>,
    controller_target: Option<&str>,
    percent: Option<u8>,
    duration_secs: f64,
) -> Result<(), String> {
    let (cfg, warnings) = read_config_file(path)?;
    for w in &warnings {
        eprintln!("warning: {w}");
    }
    if cfg.controllers.is_empty() {
        return Err("no lighting controllers configured".into());
    }

    let bindings: Vec<(Target, AppliedAnimation)> = match (scene, animation) {
        (Some(scene_name), None) => {
            let key = scene_name.to_ascii_lowercase();
            let s = cfg.scenes.get(&key).ok_or_else(|| format!("unknown scene {scene_name:?}"))?;
            s.bindings.iter().map(|b| (b.target.clone(), b.applied.clone())).collect()
        }
        (None, Some(anim_name)) => {
            let key = anim_name.to_ascii_lowercase();
            let def = cfg.animations.get(&key).ok_or_else(|| format!("unknown animation {anim_name:?}"))?;
            let target = match controller_target {
                Some(raw) => Target::parse(raw)?,
                None if cfg.controllers.len() == 1 => {
                    let only = cfg.controllers.keys().next().expect("checked len == 1");
                    Target { controller: only.clone(), segment: None }
                }
                None => {
                    return Err(
                        "pass --controller <name> (or <controller>.<segment>) when previewing --animation".into()
                    );
                }
            };
            let ctrl = cfg
                .controllers
                .get(&target.controller)
                .ok_or_else(|| format!("unknown controller {:?}", target.controller))?;
            let applied = AppliedAnimation {
                label: def.name.clone(),
                kind: def.kind.clone(),
                brightness: def.brightness.unwrap_or(DEFAULT_BRIGHTNESS),
                reverse: def.reverse.unwrap_or(false),
                transition_secs: def.transition_secs.unwrap_or(DEFAULT_TRANSITION_SECS),
                through_blank: None,
            };
            if target.segment.is_none() && !ctrl.segments.is_empty() {
                ctrl.segments
                    .keys()
                    .map(|seg| (Target { controller: ctrl.name.clone(), segment: Some(seg.clone()) }, applied.clone()))
                    .collect()
            } else {
                vec![(target, applied)]
            }
        }
        (None, None) => return Err("pass --scene <name> or --animation <name>".into()),
        (Some(_), Some(_)) => unreachable!("clap conflicts_with prevents both"),
    };

    if bindings.is_empty() {
        return Err("no targets matched".into());
    }

    let mut by_controller: BTreeMap<&str, Vec<(&Target, &AppliedAnimation)>> = BTreeMap::new();
    for (t, a) in &bindings {
        by_controller.entry(t.controller.as_str()).or_default().push((t, a));
    }

    let has_sweep = bindings.iter().any(|(_, a)| {
        evaluate_bar_at_percent(&a.kind, 0).is_some()
            || matches!(&a.kind, AnimationKind::Text(t) if t.text.contains('{'))
    });

    let mut targets = Vec::new();
    for (ctrl_name, ctrl_bindings) in by_controller {
        let controller = &cfg.controllers[ctrl_name];
        let BackendKind::Wled { endpoint, .. } = &controller.backend else {
            eprintln!("skipping Klipper controller {ctrl_name} (preview only targets WLED controllers)");
            continue;
        };
        let base_url = mdns::resolve_base_url(endpoint).await?;
        let client = WledClient::from_base_url(base_url)?;
        let caps = client.fetch_capabilities().await?;
        let (bound, bind_warnings) = bind_segments(controller, &ctrl_bindings, &caps.info);
        for w in &bind_warnings {
            eprintln!("warning: {w}");
        }
        if bound.is_empty() {
            continue;
        }
        let applied_list: Vec<AppliedAnimation> = ctrl_bindings.iter().map(|(_, a)| (*a).clone()).collect();
        let initial_pct = percent.unwrap_or(0);
        let frames = preview_frames(&bound, &applied_list, initial_pct);
        let (payload, deploy_warnings) = build_deploy_state(&caps, &bound, &frames, 0);
        for w in &deploy_warnings {
            eprintln!("warning: {w}");
        }
        client.post_state(&payload).await?;
        println!("Previewing {} segment(s) on {} ({})", bound.len(), controller.name, client.base_url());
        targets.push((client, caps, bound, applied_list, frames));
    }

    if targets.is_empty() {
        return Err("no valid segments to preview".into());
    }

    if has_sweep && percent.is_none() {
        let steps = ((duration_secs.max(0.5) * 5.0).round() as usize).max(5);
        let step_delay = Duration::from_secs_f64(duration_secs.max(0.5) / steps as f64);
        for i in 1..=steps {
            tokio::time::sleep(step_delay).await;
            let pct = ((i * 100) / steps).min(100) as u8;
            for (client, caps, bound, applied_list, prev_frames) in &mut targets {
                let next_frames = preview_frames(bound, applied_list, pct);
                if let Some((delta, _)) = build_delta_state(caps, bound, prev_frames, &next_frames) {
                    client.post_state(&delta).await?;
                    *prev_frames = next_frames;
                }
            }
        }
    }
    Ok(())
}

fn preview_frames(bound: &[BoundSegment], applied: &[AppliedAnimation], percent: u8) -> Vec<RenderedFrame> {
    let fraction = f64::from(percent.min(100)) / 100.0;
    let mut status = PrinterStatus {
        klippy_connected: true,
        print_state: Some("printing".into()),
        progress: fraction,
        ..Default::default()
    };
    status
        .readings
        .insert("heater_bed".into(), state::SensorReading { temperature: 25.0 + 35.0 * fraction, target: Some(60.0) });
    status
        .readings
        .insert("extruder".into(), state::SensorReading { temperature: 25.0 + 185.0 * fraction, target: Some(210.0) });
    let raw: Vec<RenderedFrame> = applied
        .iter()
        .map(|a| evaluate_bar_at_percent(&a.kind, percent).unwrap_or_else(|| evaluate_applied(a, &status)))
        .collect();
    quantize_frames(bound, &raw)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = <Cli as clap::Parser>::parse();
    match cli.command {
        Some(Command::ListEffects { host }) => {
            if let Err(e) = run_list_effects(&host).await {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
            return ExitCode::SUCCESS;
        }
        Some(Command::Preview { config, scene, animation, controller, percent, duration }) => {
            if let Err(e) =
                run_preview(&config, scene.as_deref(), animation.as_deref(), controller.as_deref(), percent, duration)
                    .await
            {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
            return ExitCode::SUCCESS;
        }
        None => {}
    }

    orrery_agent::init_logging();
    let lighting = Arc::new(Lighting::new(cli.config));
    let mut builder = AgentBuilder::new(NAME).version(orrery_build::VERSION).notifications(&[
        "notify_klippy_ready",
        "notify_klippy_shutdown",
        "notify_klippy_disconnected",
    ]);
    if let Some(socket) = cli.socket {
        builder = builder.socket(socket);
    }

    let l = lighting.clone();
    builder = builder.method("status", move |_| {
        let l = l.clone();
        async move { Ok(l.status_json()) }
    });
    for name in ["set_scene", "lighting_scene"] {
        let l = lighting.clone();
        builder = builder.method(name, move |params| {
            let l = l.clone();
            async move {
                let scene = params
                    .get("scene")
                    .and_then(Value::as_str)
                    .ok_or_else(|| MethodError::invalid_params("scene is required"))?;
                l.enter_scene(scene)
            }
        });
    }
    for name in ["cancel_timer", "lighting_cancel_timer"] {
        let l = lighting.clone();
        builder = builder.method(name, move |_| {
            let l = l.clone();
            async move { Ok(l.cancel_timer()) }
        });
    }

    orrery_agent::run(builder, move |agent| {
        let lighting = lighting.clone();
        async move { lighting.setup(agent).await }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_uses_only_display_status() {
        let mut st = PrinterStatus::default();

        apply_printer_object(&mut st, "virtual_sdcard", &json!({"progress": 0.34}), true);
        assert!((st.progress - 0.0).abs() < f64::EPSILON);

        apply_printer_object(&mut st, "display_status", &json!({"progress": 0.27}), true);
        assert!((st.progress - 0.27).abs() < f64::EPSILON);

        apply_printer_object(&mut st, "virtual_sdcard", &json!({"progress": 0.35}), true);
        assert!((st.progress - 0.27).abs() < f64::EPSILON);
    }
}
