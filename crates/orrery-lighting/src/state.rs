//! Printer state tracking, automatic scene triggers, and sparse active-target state.

use std::collections::{BTreeMap, HashMap};

use crate::config::{
    AppliedAnimation, BackendKind, ControllerConfig, LightingConfig, SceneConfig, SegmentBounds, Target, Trigger,
};

/// Live temperature reading for a Klipper heater or passive temperature sensor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SensorReading {
    pub temperature: f64,
    pub target: Option<f64>,
}

/// Snapshot of Klipper printer state relevant to lighting animations and `scene.on` triggers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PrinterStatus {
    pub klippy_connected: bool,
    pub klippy_shutdown: bool,
    pub homing: bool,
    pub homing_hold: bool,
    pub homing_axes: Vec<char>,
    pub homed_axes: String,
    pub display_activity: Option<f64>,
    pub display_activity_seq: u64,
    pub print_state: Option<String>,
    pub filename: Option<String>,
    pub print_duration: f64,
    pub total_duration: f64,
    pub current_layer: Option<u32>,
    pub total_layers: Option<u32>,
    pub estimated_time: Option<f64>,
    pub metadata_layers: Option<u32>,
    pub is_paused: bool,
    pub idle_state: Option<String>,
    pub progress: f64,
    pub readings: HashMap<String, SensorReading>,
}

impl PrinterStatus {
    /// Returns whether `trigger` is currently active.
    pub fn matches_trigger(&self, trigger: &Trigger) -> bool {
        if !self.klippy_connected {
            return matches!(trigger, Trigger::Disconnected);
        }
        match trigger {
            Trigger::Disconnected => false,
            Trigger::Error => self.klippy_shutdown || self.print_state.as_deref() == Some("error"),
            Trigger::Paused => self.is_paused || self.print_state.as_deref() == Some("paused"),
            Trigger::Homing => self.homing || self.homing_hold,
            Trigger::DisplayActivity => false,
            Trigger::Printing => self.print_state.as_deref() == Some("printing"),
            Trigger::Complete => self.print_state.as_deref() == Some("complete"),
            Trigger::Cancelled => self.print_state.as_deref() == Some("cancelled"),
            Trigger::Heating(heaters) => {
                if heaters.is_empty() {
                    self.readings.keys().any(|h| self.is_heater_heating(h))
                } else {
                    heaters.iter().any(|h| self.is_heater_heating(h))
                }
            }
            Trigger::Busy => self.idle_state.as_deref() == Some("Printing"),
            Trigger::Ready => !self.klippy_shutdown && self.idle_state.as_deref() == Some("Ready"),
            Trigger::Standby => !self.klippy_shutdown && self.idle_state.as_deref() == Some("Idle"),
        }
    }

    /// Returns human-readable names of currently active triggers (for `status` inspection).
    pub fn active_trigger_names(&self) -> Vec<String> {
        if !self.klippy_connected {
            return vec!["disconnected".into()];
        }
        let mut names = Vec::new();
        for (label, t) in [
            ("error", Trigger::Error),
            ("paused", Trigger::Paused),
            ("homing", Trigger::Homing),
            ("printing", Trigger::Printing),
            ("complete", Trigger::Complete),
            ("cancelled", Trigger::Cancelled),
            ("busy", Trigger::Busy),
            ("ready", Trigger::Ready),
            ("standby", Trigger::Standby),
        ] {
            if self.matches_trigger(&t) {
                names.push(label.into());
            }
        }
        for (heater, r) in &self.readings {
            if r.target.is_some_and(|t| t > 0.0 && r.temperature < t - 2.0) {
                names.push(format!("heating[{heater}]"));
            }
        }
        names
    }

    pub fn clear_klippy(&mut self) {
        self.klippy_connected = false;
        self.klippy_shutdown = false;
        self.homing = false;
        self.homing_hold = false;
        self.homing_axes.clear();
        self.homed_axes.clear();
        self.display_activity = None;
        self.print_state = None;
        self.filename = None;
        self.print_duration = 0.0;
        self.total_duration = 0.0;
        self.current_layer = None;
        self.total_layers = None;
        self.estimated_time = None;
        self.metadata_layers = None;
        self.is_paused = false;
        self.idle_state = None;
        self.progress = 0.0;
        self.readings.clear();
    }

    fn is_heater_heating(&self, heater: &str) -> bool {
        self.readings.get(heater).is_some_and(|r| match r.target {
            Some(target) => target > 0.0 && r.temperature < target - 2.0,
            None => false,
        })
    }
}

/// Picks the highest-priority scene whose `on` triggers match `status`.
pub fn matching_auto_scene<'a>(cfg: &'a LightingConfig, status: &PrinterStatus) -> Option<&'a SceneConfig> {
    cfg.scenes
        .values()
        .filter(|scene| scene.on.iter().any(|t| status.matches_trigger(t)))
        .max_by(|a, b| a.priority.cmp(&b.priority).then_with(|| b.name.cmp(&a.name)))
}

/// Applies `scene` sparsely onto `active_targets`, updating only the targets listed in `scene`
/// and evicting any previously active target on the same controller whose bounds intersect.
pub fn apply_scene_to_targets(
    active_targets: &mut BTreeMap<Target, AppliedAnimation>,
    scene: &SceneConfig,
    controllers: &BTreeMap<String, ControllerConfig>,
) {
    for binding in &scene.bindings {
        if binding.target.segment.is_none() {
            active_targets.retain(|existing_target, _| existing_target.controller != binding.target.controller);
        } else if let Some(new_bounds) = target_bounds(controllers, &binding.target) {
            active_targets.retain(|existing_target, _| {
                if existing_target.controller != binding.target.controller {
                    return true;
                }
                match target_bounds(controllers, existing_target) {
                    Some(existing_bounds) => !existing_bounds.intersects(&new_bounds),
                    None => true,
                }
            });
        }
        active_targets.insert(binding.target.clone(), binding.applied.clone());
    }
}

fn target_bounds(controllers: &BTreeMap<String, ControllerConfig>, target: &Target) -> Option<SegmentBounds> {
    let ctrl = controllers.get(&target.controller)?;
    if let Some(seg) = &target.segment {
        return ctrl.segments.get(seg).copied();
    }
    match &ctrl.backend {
        BackendKind::Wled { matrix: Some(m), .. } => Some(SegmentBounds::rect(0, 0, m.width, m.height)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_toml_file;

    #[test]
    fn selects_highest_priority_matching_trigger_and_applies_sparsely() {
        let toml = r##"
[lighting.controller.case]
host = "192.168.1.50"
segments = { bar = [0, 10], nozzle = [10, 12] }

[lighting.scene.ready]
on = "ready"
"case.bar" = { type = "solid", color = "#0044ff" }
"case.nozzle" = { type = "solid", color = "#ffffff", brightness = 50 }

[lighting.scene.heating]
on = "heating[heater_bed]"
"case.bar" = { type = "thermometer", heater = "heater_bed" }

[lighting.scene.error]
on = "error"
"case.bar" = { type = "blink", color = "#ff0000" }
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");

        let mut st = PrinterStatus { klippy_connected: true, idle_state: Some("Ready".into()), ..Default::default() };
        let mut targets = BTreeMap::new();

        let ready = matching_auto_scene(&cfg, &st).unwrap();
        assert_eq!(ready.name, "ready");
        apply_scene_to_targets(&mut targets, ready, &cfg.controllers);
        assert_eq!(targets.len(), 2);

        // Heating only mentions case.bar -> case.nozzle stays at ready's white setting!
        st.readings.insert("heater_bed".into(), SensorReading { temperature: 35.0, target: Some(60.0) });
        let heating = matching_auto_scene(&cfg, &st).unwrap();
        assert_eq!(heating.name, "heating");
        apply_scene_to_targets(&mut targets, heating, &cfg.controllers);
        assert_eq!(targets[&Target::parse("case.nozzle").unwrap()].brightness, 50);

        // Error outranks heating.
        st.klippy_shutdown = true;
        assert_eq!(matching_auto_scene(&cfg, &st).unwrap().name, "error");
    }

    #[test]
    fn activating_merged_2d_region_evicts_intersecting_targets() {
        let toml = r##"
[lighting.controller.panel]
host = "192.168.1.50"
matrix = [32, 8]
segments = { q1 = [0, 0, 8, 8], q2 = [8, 0, 16, 8], q3 = [16, 0, 24, 8], left_half = [0, 0, 16, 8] }

[lighting.scene.split]
"panel.q1" = { type = "solid", color = "#ff0000" }
"panel.q2" = { type = "solid", color = "#00ff00" }
"panel.q3" = { type = "solid", color = "#0000ff" }

[lighting.scene.merged]
"panel.left_half" = { type = "solid", color = "#ffffff" }
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");

        let mut targets = BTreeMap::new();
        apply_scene_to_targets(&mut targets, &cfg.scenes["split"], &cfg.controllers);
        assert_eq!(targets.len(), 3);

        apply_scene_to_targets(&mut targets, &cfg.scenes["merged"], &cfg.controllers);
        assert_eq!(targets.len(), 2);
        assert!(targets.contains_key(&Target::parse("panel.left_half").unwrap()));
        assert!(targets.contains_key(&Target::parse("panel.q3").unwrap()));
        assert!(!targets.contains_key(&Target::parse("panel.q1").unwrap()));
        assert!(!targets.contains_key(&Target::parse("panel.q2").unwrap()));
    }
}
