//! orrery-lighting: lighting controller integration as an orrery agent
//! (docs/design/2026-11-22-led-controllers.md).
//!
//! Reads human-readable `[lighting.*]` sections from `orrery.toml` (or from `--config`), deploys
//! segment and animation configuration live to stock WLED controllers over IP (`POST /json/state`,
//! RAM only), reacts to Klipper printer states and macro overrides, and provides `preview` and
//! `list-effects` CLI subcommands for testing animations directly on hardware.

mod animation;
mod backend;
mod config;
mod state;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use orrery_agent::{Agent, AgentBuilder, MethodError};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use animation::{RenderedFrame, evaluate_animation, evaluate_bar_at_percent};
use backend::wled::{
    BoundSegment, WledCapabilities, WledClient, bind_segments, build_delta_state, build_deploy_state, quantize_frames,
};
use config::{
    AnimationConfig, AnimationKind, BackendKind, ControllerConfig, LightingConfig, MaxTemp, Target, parse_toml_file,
};
use state::{PrinterStatus, SensorReading, resolve_controller_animations};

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
    /// Preview an animation or state directly on a WLED controller (no Orrery needed).
    Preview {
        /// Path to a TOML config containing `[lighting.*]` (or `[controller.*]`, `[animation.*]`).
        #[arg(long)]
        config: PathBuf,
        /// Animation name to preview.
        #[arg(long, conflicts_with = "state")]
        animation: Option<String>,
        /// State name to preview (plays all animations defined for that state).
        #[arg(long, conflicts_with = "animation")]
        state: Option<String>,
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

struct Lighting {
    config_file: Option<PathBuf>,
    config: OnceLock<LightingConfig>,
    agent: Mutex<Option<Agent>>,
    status: watch::Sender<PrinterStatus>,
    warnings: Mutex<WarningStore>,
}

impl Lighting {
    fn new(config_file: Option<PathBuf>) -> Self {
        Self {
            config_file,
            config: OnceLock::new(),
            agent: Mutex::new(None),
            status: watch::Sender::new(PrinterStatus::default()),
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

        agent.register_endpoint("status", &["GET"]).await?;
        agent.register_endpoint("set_state", &["POST"]).await?;
        agent.register_endpoint("clear_state", &["POST"]).await?;
        agent.register_remote_method("lighting_set_state").await?;
        agent.register_remote_method("lighting_clear_state").await?;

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
                        tracing::info!("Klippy shutdown — marking error state and clearing readings");
                        l.status.send_modify(|s| {
                            s.klippy_connected = true;
                            s.klippy_shutdown = true;
                            s.readings.clear();
                        });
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
        let controllers = agent.config(Some("lighting controller")).await?;
        let animations = agent.config(Some("lighting animation")).await?;
        let states = agent.config(Some("lighting state")).await?;
        Ok(config::parse_sections(controllers.as_ref(), animations.as_ref(), states.as_ref()))
    }

    fn spawn_workers(self: &Arc<Self>) {
        let Some(cfg) = self.config() else { return };
        for controller in cfg.controllers.values() {
            let has_animations = cfg.animations.values().any(|a| a.target.controller == controller.name);
            if !has_animations {
                tracing::info!("Lighting controller {}: no animations configured, skipping", controller.name);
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
    async fn subscribe_printer(&self) {
        let Some(agent) = self.agent() else { return };
        let Some(cfg) = self.config() else { return };
        let heaters = configured_heaters(cfg);

        self.status.send_modify(|s| {
            s.klippy_connected = true;
            s.klippy_shutdown = false;
        });

        let mut warnings = Vec::new();
        let mut available_heaters: Option<BTreeSet<String>> = None;
        let mut available_all: Option<BTreeSet<String>> = None;

        if !heaters.is_empty()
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

        if needs_printer_state_objects(cfg) {
            objects.insert("print_stats".into(), json!(["state"]));
            objects.insert("idle_timeout".into(), json!(["state"]));
            objects.insert("virtual_sdcard".into(), json!(["progress"]));
            objects.insert("display_status".into(), json!(["progress"]));
            objects.insert("pause_resume".into(), json!(["is_paused"]));
            objects.insert("webhooks".into(), json!(["state"]));
        }

        for w in &warnings {
            tracing::warn!("{w}");
        }
        self.set_klippy_warnings(warnings).await;

        if objects.is_empty() {
            return;
        }
        match agent.call("printer.objects.subscribe", json!({"objects": objects})).await {
            Ok(reply) => {
                if let Some(status) = reply.get("status") {
                    self.seed_status(status);
                }
            }
            Err(e) => tracing::warn!("Can't subscribe to Klipper objects for lighting: {e}"),
        }
    }

    /// Seeds initial status from `printer.objects.subscribe` without overwriting newer
    /// `notify_status_update` values that arrived while subscribing.
    fn seed_status(&self, status: &Value) {
        let Some(map) = status.as_object() else { return };
        let Some(cfg) = self.config() else { return };
        let watched = configured_heaters(cfg);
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
                apply_printer_object(st, name, val);
            }
            *st != before
        });
    }

    fn apply_status_update(&self, status: &Value) {
        let Some(map) = status.as_object() else { return };
        let Some(cfg) = self.config() else { return };
        let watched = configured_heaters(cfg);
        self.status.send_if_modified(|st| {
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
                apply_printer_object(st, name, val);
            }
            *st != before
        });
    }

    fn clear_printer_state(&self) {
        self.status.send_if_modified(|st| {
            let before = st.clone();
            st.clear_klippy();
            *st != before
        });
    }

    fn set_manual_state(&self, params: &Value) -> Result<Value, MethodError> {
        let state = params
            .get("state")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MethodError::invalid_params("state is required"))?;
        let exclusive = params.get("exclusive").and_then(Value::as_bool).unwrap_or(false);
        self.status.send_modify(|st| {
            if exclusive {
                st.manual_states.clear();
            }
            st.manual_states.insert(state.clone());
        });
        let active: Vec<String> = self.status.borrow().active_states().into_iter().collect();
        Ok(json!({"active_states": active}))
    }

    fn clear_manual_state(&self, params: &Value) -> Result<Value, MethodError> {
        let clear_all = params.get("clear_all").and_then(Value::as_bool).unwrap_or(false);
        let state = params
            .get("state")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        if !clear_all && state.is_none() {
            return Err(MethodError::invalid_params("provide state or clear_all = true"));
        }
        self.status.send_modify(|st| {
            if clear_all {
                st.manual_states.clear();
            } else if let Some(name) = &state {
                st.manual_states.remove(name);
            }
        });
        let active: Vec<String> = self.status.borrow().active_states().into_iter().collect();
        Ok(json!({"active_states": active}))
    }

    fn status_json(&self) -> Value {
        let st = self.status.borrow();
        let active: Vec<String> = st.active_states().into_iter().collect();
        let manual: Vec<String> = st.manual_states.iter().cloned().collect();
        let active_set = st.active_states();
        let mut selected = Map::new();
        if let Some(cfg) = self.config() {
            for controller in cfg.controllers.keys() {
                let anims: Vec<String> = resolve_controller_animations(cfg, controller, &active_set)
                    .into_iter()
                    .map(|a| a.name.clone())
                    .collect();
                selected.insert(controller.clone(), json!(anims));
            }
        }
        json!({
            "klippy_connected": st.klippy_connected,
            "klippy_shutdown": st.klippy_shutdown,
            "print_state": st.print_state,
            "idle_state": st.idle_state,
            "progress": st.progress,
            "active_states": active,
            "manual_states": manual,
            "controller_animations": selected,
        })
    }

    /// Independent worker task for one controller: deploys on connect/reconnect, switches
    /// layouts when printer states change, rate-limits live updates to at most 2 Hz, and retries
    /// with backoff when unreachable.
    async fn run_controller(self: Arc<Self>, controller: ControllerConfig) {
        let BackendKind::Wled = controller.backend;
        let client = match WledClient::new(&controller) {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("Lighting controller {}: {e}", controller.name);
                tracing::warn!("{msg}");
                self.set_controller_warnings(&controller.name, vec![msg]).await;
                return;
            }
        };

        let mut status_rx = self.status.subscribe();
        let mut retry_delay = INITIAL_RETRY_DELAY;
        let mut last_error: Option<String> = None;

        loop {
            let initial_status = status_rx.borrow_and_update().clone();
            match self.deploy_wled(&client, &controller, &initial_status).await {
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

                    if let Err(e) = self.drive_wled(&client, &controller, deployed, &mut status_rx).await {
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

    async fn deploy_wled(
        &self,
        client: &WledClient,
        controller: &ControllerConfig,
        status: &PrinterStatus,
    ) -> Result<Deployed, String> {
        let caps = client.fetch_capabilities().await?;
        let Some(cfg) = self.config() else {
            return Err("lighting configuration not initialized".into());
        };
        let active_states = status.active_states();
        let anims = resolve_controller_animations(cfg, &controller.name, &active_states);
        let (bound, mut warnings) = bind_segments(controller, &anims, &caps.info);
        let frames = evaluate_for_bound(&bound, cfg, status);
        let (payload, deploy_warnings) = build_deploy_state(&caps, &bound, &frames, 0);
        warnings.extend(deploy_warnings);
        for w in &warnings {
            tracing::warn!("{w}");
        }
        if !bound.is_empty() {
            client.post_state(&payload).await?;
        }
        tracing::info!(
            "Deployed {} animation(s) to WLED controller {} ({}, firmware {}, {} LEDs)",
            bound.len(),
            controller.name,
            client.base_url(),
            caps.info.ver.as_deref().unwrap_or("unknown"),
            caps.info.leds.count
        );
        Ok(Deployed { caps, bound, last_frames: frames, warnings })
    }

    async fn drive_wled(
        &self,
        client: &WledClient,
        controller: &ControllerConfig,
        mut deployed: Deployed,
        status_rx: &mut watch::Receiver<PrinterStatus>,
    ) -> Result<(), String> {
        let Some(cfg) = self.config() else { return Ok(()) };
        let mut last_send = Instant::now();
        loop {
            if status_rx.changed().await.is_err() {
                return Ok(());
            }
            let elapsed = last_send.elapsed();
            if elapsed < MIN_UPDATE_INTERVAL {
                tokio::time::sleep(MIN_UPDATE_INTERVAL - elapsed).await;
            }
            let current_status = status_rx.borrow_and_update().clone();
            let active_states = current_status.active_states();
            let anims = resolve_controller_animations(cfg, &controller.name, &active_states);
            let (bound, mut warnings) = bind_segments(controller, &anims, &deployed.caps.info);
            let current_frames = evaluate_for_bound(&bound, cfg, &current_status);

            if bound != deployed.bound {
                let prev_count = deployed.bound.len();
                let (payload, deploy_warnings) =
                    build_deploy_state(&deployed.caps, &bound, &current_frames, prev_count);
                warnings.extend(deploy_warnings);
                if !bound.is_empty() || prev_count > 0 {
                    tracing::debug!("Re-deploying WLED controller {} after state change: {payload}", controller.name);
                    client.post_state(&payload).await?;
                    last_send = Instant::now();
                }
                deployed.bound = bound;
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
    last_frames: Vec<RenderedFrame>,
    warnings: Vec<String>,
}

fn evaluate_for_bound(bound: &[BoundSegment], cfg: &LightingConfig, status: &PrinterStatus) -> Vec<RenderedFrame> {
    let raw: Vec<RenderedFrame> =
        bound.iter().map(|seg| evaluate_animation(&cfg.animations[&seg.animation_name], status)).collect();
    quantize_frames(bound, &raw)
}

fn apply_printer_object(st: &mut PrinterStatus, name: &str, val: &Value) {
    let Some(obj) = val.as_object() else { return };
    match name {
        "print_stats" => {
            if let Some(state) = obj.get("state").and_then(Value::as_str) {
                st.print_state = Some(state.to_owned());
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
        "virtual_sdcard" | "display_status" => {
            if let Some(p) = obj.get("progress").and_then(Value::as_f64) {
                st.progress = p.clamp(0.0, 1.0);
            }
        }
        "webhooks" => {
            if let Some(state) = obj.get("state").and_then(Value::as_str) {
                st.klippy_shutdown = matches!(state, "shutdown" | "error");
            }
        }
        _ => {}
    }
}

/// Collects every configured Klipper heater/sensor name and whether any animation uses
/// `max_temp = "target"` on it.
fn configured_heaters(cfg: &LightingConfig) -> BTreeMap<String, bool> {
    let mut out = BTreeMap::new();
    for anim in cfg.animations.values() {
        if let AnimationKind::Thermometer(t) = &anim.kind {
            let entry = out.entry(t.heater.clone()).or_insert(false);
            if matches!(t.max_temp, MaxTemp::Target) {
                *entry = true;
            }
        }
    }
    out
}

fn needs_printer_state_objects(cfg: &LightingConfig) -> bool {
    !cfg.states.is_empty() || cfg.animations.values().any(|a| matches!(a.kind, AnimationKind::Progress(_)))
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
        format!("http://{host}")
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
    animation: Option<&str>,
    state: Option<&str>,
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

    let anims: Vec<&AnimationConfig> = match (animation, state) {
        (Some(name), None) => {
            let key = name.to_ascii_lowercase();
            let anim = cfg.animations.get(&key).ok_or_else(|| format!("unknown animation {name:?}"))?;
            vec![anim]
        }
        (None, Some(state_name)) => {
            let key = state_name.to_ascii_lowercase();
            let st =
                cfg.states.iter().find(|s| s.name == key).ok_or_else(|| format!("unknown state {state_name:?}"))?;
            let mut claimed: BTreeSet<&Target> = BTreeSet::new();
            st.animations.iter().filter_map(|n| cfg.animations.get(n)).filter(|a| claimed.insert(&a.target)).collect()
        }
        (None, None) => return Err("pass --animation <name> or --state <name>".into()),
        (Some(_), Some(_)) => unreachable!("clap conflicts_with prevents both"),
    };

    if anims.is_empty() {
        return Err("no animations matched".into());
    }

    // Group animations by controller.
    let mut by_controller: BTreeMap<&str, Vec<&AnimationConfig>> = BTreeMap::new();
    for anim in anims {
        by_controller.entry(anim.target.controller.as_str()).or_default().push(anim);
    }

    let has_bar = by_controller
        .values()
        .flatten()
        .any(|a| matches!(a.kind, AnimationKind::Thermometer(_) | AnimationKind::Progress(_)));

    let mut targets = Vec::new();
    for (ctrl_name, ctrl_anims) in by_controller {
        let controller = &cfg.controllers[ctrl_name];
        let client = WledClient::new(controller)?;
        let caps = client.fetch_capabilities().await?;
        let (bound, bind_warnings) = bind_segments(controller, &ctrl_anims, &caps.info);
        for w in &bind_warnings {
            eprintln!("warning: {w}");
        }
        if bound.is_empty() {
            continue;
        }
        let initial_pct = percent.unwrap_or(0);
        let frames = preview_frames(&bound, &cfg, initial_pct);
        let (payload, deploy_warnings) = build_deploy_state(&caps, &bound, &frames, 0);
        for w in &deploy_warnings {
            eprintln!("warning: {w}");
        }
        client.post_state(&payload).await?;
        println!("Previewing {} animation(s) on {} ({})", bound.len(), controller.name, client.base_url());
        targets.push((client, caps, bound, frames));
    }

    if targets.is_empty() {
        return Err("no valid segments to preview".into());
    }

    if has_bar && percent.is_none() {
        let steps = ((duration_secs.max(0.5) * 5.0).round() as usize).max(5);
        let step_delay = Duration::from_secs_f64(duration_secs.max(0.5) / steps as f64);
        for i in 1..=steps {
            tokio::time::sleep(step_delay).await;
            let pct = ((i * 100) / steps).min(100) as u8;
            for (client, caps, bound, prev_frames) in &mut targets {
                let next_frames = preview_frames(bound, &cfg, pct);
                if let Some((delta, _)) = build_delta_state(caps, bound, prev_frames, &next_frames) {
                    client.post_state(&delta).await?;
                    *prev_frames = next_frames;
                }
            }
        }
    }
    Ok(())
}

fn preview_frames(bound: &[BoundSegment], cfg: &LightingConfig, percent: u8) -> Vec<RenderedFrame> {
    let status = PrinterStatus { klippy_connected: true, ..Default::default() };
    let raw: Vec<RenderedFrame> = bound
        .iter()
        .map(|seg| {
            let anim = &cfg.animations[&seg.animation_name];
            evaluate_bar_at_percent(anim, percent).unwrap_or_else(|| evaluate_animation(anim, &status))
        })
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
        Some(Command::Preview { config, animation, state, percent, duration }) => {
            if let Err(e) = run_preview(&config, animation.as_deref(), state.as_deref(), percent, duration).await {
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
    for name in ["set_state", "lighting_set_state"] {
        let l = lighting.clone();
        builder = builder.method(name, move |params| {
            let l = l.clone();
            async move { l.set_manual_state(&params) }
        });
    }
    for name in ["clear_state", "lighting_clear_state"] {
        let l = lighting.clone();
        builder = builder.method(name, move |params| {
            let l = l.clone();
            async move { l.clear_manual_state(&params) }
        });
    }

    orrery_agent::run(builder, move |agent| {
        let lighting = lighting.clone();
        async move { lighting.setup(agent).await }
    })
    .await
}
