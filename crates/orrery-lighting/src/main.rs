//! orrery-lighting: lighting controller integration as an orrery agent
//! (docs/design/2026-11-22-led-controllers.md).
//!
//! Stage 1 reads human-readable `[lighting.*]` sections from `orrery.toml` (or from `--config`),
//! deploys segment and animation configuration live to stock WLED controllers over IP
//! (`POST /json/state`, RAM only), and drives heater-temperature thermometer animations from
//! Klipper's status updates.

mod animation;
mod backend;
mod config;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use orrery_agent::{Agent, AgentBuilder};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use animation::{SensorReading, ThermometerFrame, evaluate_thermometer};
use backend::wled::{
    BoundSegment, PERCENT_EFFECT_NAME, WledClient, bind_segments, build_delta_state, build_deploy_state, find_effect_id,
};
use config::{AnimationConfig, AnimationKind, BackendKind, ControllerConfig, LightingConfig, MaxTemp};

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
    readings: watch::Sender<HashMap<String, SensorReading>>,
    warnings: Mutex<WarningStore>,
}

impl Lighting {
    fn new(config_file: Option<PathBuf>) -> Self {
        Self {
            config_file,
            config: OnceLock::new(),
            agent: Mutex::new(None),
            readings: watch::Sender::new(HashMap::new()),
            warnings: Mutex::new(WarningStore::default()),
        }
    }

    fn agent(&self) -> Option<Agent> {
        self.agent.lock().expect("agent lock").clone()
    }

    fn config(&self) -> Option<&LightingConfig> {
        self.config.get()
    }

    /// Sends the aggregated warning list to orrery when it changed (or unconditionally on
    /// reconnect).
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
                tracing::debug!("Received notification: {}", n.method);
                match n.method.as_str() {
                    "notify_status_update" => {
                        if let Some(status) = n.params.get(0) {
                            l.apply_status_update(status);
                        }
                    }
                    "notify_klippy_ready" => {
                        let l = l.clone();
                        tokio::spawn(async move { l.subscribe_heaters().await });
                    }
                    "notify_klippy_disconnected" | "notify_klippy_shutdown" => {
                        tracing::info!("Klippy {} — clearing thermometer readings", n.method);
                        l.clear_readings();
                        let l = l.clone();
                        tokio::spawn(async move { l.set_klippy_warnings(Vec::new()).await });
                    }
                    _ => {}
                }
            }
        });

        let info = agent.call("server.info", Value::Null).await?;
        if info["klippy_state"] == "ready" {
            self.subscribe_heaters().await;
        } else {
            self.clear_readings();
        }
        Ok(())
    }

    async fn load_config(&self, agent: &Agent) -> Result<(LightingConfig, Vec<String>), orrery_agent::Error> {
        if let Some(path) = &self.config_file {
            match std::fs::read_to_string(path) {
                Ok(text) => match config::parse_toml_file(&text) {
                    Ok(parsed) => return Ok(parsed),
                    Err(e) => {
                        return Ok((
                            LightingConfig::default(),
                            vec![format!("Lighting config {}: {e}", path.display())],
                        ));
                    }
                },
                Err(e) => {
                    return Ok((
                        LightingConfig::default(),
                        vec![format!("Can't read lighting config {}: {e}", path.display())],
                    ));
                }
            }
        }
        let controllers = agent.config(Some("lighting controller")).await?;
        let animations = agent.config(Some("lighting animation")).await?;
        Ok(config::parse_sections(controllers.as_ref(), animations.as_ref()))
    }

    fn spawn_workers(self: &Arc<Self>) {
        let Some(cfg) = self.config() else { return };
        for controller in cfg.controllers.values() {
            let animations: Vec<AnimationConfig> =
                cfg.animations.iter().filter(|a| a.target.controller == controller.name).cloned().collect();
            if animations.is_empty() {
                tracing::info!("Lighting controller {}: no animations configured, skipping", controller.name);
                continue;
            }
            let lighting = self.clone();
            let controller = controller.clone();
            tokio::spawn(async move {
                lighting.run_controller(controller, animations).await;
            });
        }
    }

    /// Queries Klipper's available heaters/sensors, validates configured names, subscribes to only
    /// the configured objects, and seeds initial temperature readings.
    async fn subscribe_heaters(&self) {
        let Some(agent) = self.agent() else { return };
        let Some(cfg) = self.config() else { return };
        let heaters = configured_heaters(cfg);
        if heaters.is_empty() {
            return;
        }

        let mut warnings = Vec::new();
        let mut available_heaters: Option<BTreeSet<String>> = None;
        let mut available_all: Option<BTreeSet<String>> = None;

        if let Ok(reply) = agent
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
            Err(e) => tracing::warn!("Can't subscribe to Klipper heaters for lighting: {e}"),
        }
    }

    /// Seeds initial readings from `printer.objects.subscribe` without clobbering any newer
    /// `notify_status_update` that arrived while the subscribe task was waking up.
    fn seed_status(&self, status: &Value) {
        let Some(map) = status.as_object() else { return };
        let Some(cfg) = self.config() else { return };
        let watched = configured_heaters(cfg);
        if watched.is_empty() {
            return;
        }
        self.readings.send_if_modified(|readings| {
            let mut changed = false;
            for (name, val) in map {
                if !watched.contains_key(name) || readings.contains_key(name) {
                    continue;
                }
                let Some(obj) = val.as_object() else { continue };
                if let Some(temperature) = obj.get("temperature").and_then(Value::as_f64) {
                    let target = obj.get("target").and_then(Value::as_f64);
                    readings.insert(name.clone(), SensorReading { temperature, target });
                    changed = true;
                }
            }
            changed
        });
    }

    fn apply_status_update(&self, status: &Value) {
        let Some(map) = status.as_object() else { return };
        let Some(cfg) = self.config() else { return };
        let watched = configured_heaters(cfg);
        if watched.is_empty() {
            return;
        }
        self.readings.send_if_modified(|readings| {
            let mut changed = false;
            for (name, val) in map {
                if !watched.contains_key(name) {
                    continue;
                }
                let Some(obj) = val.as_object() else { continue };
                let temp = obj.get("temperature").and_then(Value::as_f64);
                let target = obj.get("target").and_then(Value::as_f64);
                match readings.get_mut(name) {
                    Some(existing) => {
                        let old = *existing;
                        if let Some(t) = temp {
                            existing.temperature = t;
                        }
                        if obj.contains_key("target") {
                            existing.target = target;
                        }
                        if *existing != old {
                            changed = true;
                        }
                    }
                    None => {
                        if let Some(t) = temp {
                            readings.insert(name.clone(), SensorReading { temperature: t, target });
                            changed = true;
                        }
                    }
                }
            }
            changed
        });
    }

    fn clear_readings(&self) {
        self.readings.send_if_modified(|readings| {
            if readings.is_empty() {
                false
            } else {
                readings.clear();
                true
            }
        });
    }

    /// Independent worker task for one controller: deploys on connect/reconnect, rate-limits live
    /// updates to at most 2 Hz, and retries with backoff when unreachable.
    async fn run_controller(self: Arc<Self>, controller: ControllerConfig, animations: Vec<AnimationConfig>) {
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

        let mut readings_rx = self.readings.subscribe();
        let mut retry_delay = INITIAL_RETRY_DELAY;
        let mut last_error: Option<String> = None;

        loop {
            let initial_readings = readings_rx.borrow_and_update().clone();
            match self.deploy_wled(&client, &controller, &animations, &initial_readings).await {
                Ok(Deployed { bound, last_frames, warnings }) => {
                    if last_error.is_some() {
                        tracing::info!(
                            "Lighting controller {} ({}) connected and deployed",
                            controller.name,
                            client.base_url()
                        );
                    }
                    last_error = None;
                    retry_delay = INITIAL_RETRY_DELAY;
                    self.set_controller_warnings(&controller.name, warnings).await;

                    if let Err(e) =
                        self.drive_wled(&client, &controller, &animations, &bound, last_frames, &mut readings_rx).await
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

    async fn deploy_wled(
        &self,
        client: &WledClient,
        controller: &ControllerConfig,
        animations: &[AnimationConfig],
        readings: &HashMap<String, SensorReading>,
    ) -> Result<Deployed, String> {
        let info = client.fetch_info().await?;
        let effects = client.fetch_effects().await?;
        let percent_fx = find_effect_id(&effects, PERCENT_EFFECT_NAME)
            .ok_or_else(|| format!("WLED firmware does not expose the {PERCENT_EFFECT_NAME:?} effect in /json/eff"))?;

        let anim_refs: Vec<&AnimationConfig> = animations.iter().collect();
        let (bound, warnings) = bind_segments(controller, &anim_refs, &info);
        for w in &warnings {
            tracing::warn!("{w}");
        }
        if bound.is_empty() {
            return Ok(Deployed { bound, last_frames: Vec::new(), warnings });
        }

        let frames = evaluate_bound(&bound, animations, readings);
        let payload = build_deploy_state(percent_fx, &bound, &frames);
        client.post_state(&payload).await?;
        tracing::info!(
            "Deployed {} animation(s) to WLED controller {} ({}, firmware {}, {} LEDs)",
            bound.len(),
            controller.name,
            client.base_url(),
            info.ver.as_deref().unwrap_or("unknown"),
            info.leds.count
        );
        Ok(Deployed { bound, last_frames: frames, warnings })
    }

    async fn drive_wled(
        &self,
        client: &WledClient,
        controller: &ControllerConfig,
        animations: &[AnimationConfig],
        bound: &[BoundSegment],
        mut last_frames: Vec<ThermometerFrame>,
        readings_rx: &mut watch::Receiver<HashMap<String, SensorReading>>,
    ) -> Result<(), String> {
        let mut last_send = Instant::now();
        loop {
            if readings_rx.changed().await.is_err() {
                return Ok(());
            }
            if bound.is_empty() {
                continue;
            }
            let elapsed = last_send.elapsed();
            if elapsed < MIN_UPDATE_INTERVAL {
                tokio::time::sleep(MIN_UPDATE_INTERVAL - elapsed).await;
            }
            let current_frames = {
                let readings = readings_rx.borrow_and_update();
                evaluate_bound(bound, animations, &readings)
            };
            if let Some(delta) = build_delta_state(bound, &last_frames, &current_frames) {
                tracing::debug!("Updating WLED controller {}: {delta}", controller.name);
                client.post_state(&delta).await?;
                last_frames = current_frames;
                last_send = Instant::now();
            }
        }
    }
}

struct Deployed {
    bound: Vec<BoundSegment>,
    last_frames: Vec<ThermometerFrame>,
    warnings: Vec<String>,
}

fn evaluate_bound(
    bound: &[BoundSegment],
    animations: &[AnimationConfig],
    readings: &HashMap<String, SensorReading>,
) -> Vec<ThermometerFrame> {
    bound
        .iter()
        .map(|seg| {
            let anim = animations
                .iter()
                .find(|a| a.name == seg.animation_name)
                .expect("bound segment matches configured animation");
            let AnimationKind::Thermometer(t) = &anim.kind;
            evaluate_thermometer(t, readings.get(&t.heater))
        })
        .collect()
}

/// Collects every configured Klipper heater/sensor name and whether any animation uses
/// `max_temp = "target"` on it.
fn configured_heaters(cfg: &LightingConfig) -> BTreeMap<String, bool> {
    let mut out = BTreeMap::new();
    for anim in &cfg.animations {
        let AnimationKind::Thermometer(t) = &anim.kind;
        let entry = out.entry(t.heater.clone()).or_insert(false);
        if matches!(t.max_temp, MaxTemp::Target) {
            *entry = true;
        }
    }
    out
}

fn string_set(value: Option<&Value>) -> BTreeSet<String> {
    value.and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_str().map(str::to_owned)).collect()
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cli = <Cli as clap::Parser>::parse();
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
    orrery_agent::run(builder, move |agent| {
        let lighting = lighting.clone();
        async move { lighting.setup(agent).await }
    })
    .await
}
