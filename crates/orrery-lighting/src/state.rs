//! Printer state tracking, automatic scene triggers, and sparse active-target state.

use std::collections::{BTreeMap, HashMap};

use crate::config::{AppliedAnimation, LightingConfig, SceneConfig, Target};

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
    pub print_state: Option<String>,
    pub is_paused: bool,
    pub idle_state: Option<String>,
    pub progress: f64,
    pub readings: HashMap<String, SensorReading>,
}

impl PrinterStatus {
    /// Returns the currently active automatic printer-state trigger names.
    pub fn active_triggers(&self) -> Vec<&'static str> {
        if !self.klippy_connected {
            return vec!["disconnected"];
        }
        let mut triggers = Vec::new();
        if self.klippy_shutdown || self.print_state.as_deref() == Some("error") {
            triggers.push("error");
        }
        if self.is_paused || self.print_state.as_deref() == Some("paused") {
            triggers.push("paused");
        }
        match self.print_state.as_deref() {
            Some("printing") => triggers.push("printing"),
            Some("complete") => {
                triggers.push("complete");
                triggers.push("done");
            }
            Some("cancelled") => triggers.push("cancelled"),
            _ => {}
        }
        if self.is_heating() {
            triggers.push("heating");
        }
        match self.idle_state.as_deref() {
            Some("Printing") => triggers.push("busy"),
            Some("Ready") if !self.klippy_shutdown => {
                triggers.push("ready");
                triggers.push("idle");
            }
            Some("Idle") if !self.klippy_shutdown => triggers.push("standby"),
            _ => {}
        }
        triggers
    }

    pub fn clear_klippy(&mut self) {
        self.klippy_connected = false;
        self.klippy_shutdown = false;
        self.print_state = None;
        self.is_paused = false;
        self.idle_state = None;
        self.progress = 0.0;
        self.readings.clear();
    }

    fn is_heating(&self) -> bool {
        self.readings.values().any(|r| match r.target {
            Some(target) => target > 0.0 && r.temperature < target - 2.0,
            None => false,
        })
    }
}

/// Picks the highest-priority scene whose `on` triggers match `status`.
pub fn matching_auto_scene<'a>(cfg: &'a LightingConfig, status: &PrinterStatus) -> Option<&'a SceneConfig> {
    let active = status.active_triggers();
    cfg.scenes
        .values()
        .filter(|scene| scene.on.iter().any(|t| active.contains(&t.as_str())))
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
on = "heating"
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
