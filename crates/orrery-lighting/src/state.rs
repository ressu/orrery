//! Printer state tracking, automatic scene triggers, and sparse active-target state.

use std::collections::{BTreeMap, HashMap};

use crate::config::{AppliedAnimation, LightingConfig, SceneConfig, Target, Trigger};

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
    pub display_activity: Option<f64>,
    pub display_activity_seq: u64,
    pub print_state: Option<String>,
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
            Trigger::Homing => self.homing,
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
        self.display_activity = None;
        self.print_state = None;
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

/// Applies `scene` sparsely onto `active_targets`, updating only the targets listed in `scene`.
pub fn apply_scene_to_targets(active_targets: &mut BTreeMap<Target, AppliedAnimation>, scene: &SceneConfig) {
    for binding in &scene.bindings {
        active_targets.insert(binding.target.clone(), binding.applied.clone());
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
        apply_scene_to_targets(&mut targets, ready);
        assert_eq!(targets.len(), 2);

        // Heating only mentions case.bar -> case.nozzle stays at ready's white setting!
        st.readings.insert("heater_bed".into(), SensorReading { temperature: 35.0, target: Some(60.0) });
        let heating = matching_auto_scene(&cfg, &st).unwrap();
        assert_eq!(heating.name, "heating");
        apply_scene_to_targets(&mut targets, heating);
        assert_eq!(targets[&Target::parse("case.nozzle").unwrap()].brightness, 50);

        // Error outranks heating.
        st.klippy_shutdown = true;
        assert_eq!(matching_auto_scene(&cfg, &st).unwrap().name, "error");
    }
}
