//! Printer state tracking and priority-based animation arbitration.

use std::collections::{BTreeSet, HashMap};

use crate::config::{AnimationConfig, LightingConfig, Target};

/// Live temperature reading for a Klipper heater or passive temperature sensor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SensorReading {
    pub temperature: f64,
    pub target: Option<f64>,
}

/// Snapshot of Klipper printer state relevant to lighting animations and state selection.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PrinterStatus {
    pub klippy_connected: bool,
    pub klippy_shutdown: bool,
    pub print_state: Option<String>,
    pub is_paused: bool,
    pub idle_state: Option<String>,
    pub progress: f64,
    pub readings: HashMap<String, SensorReading>,
    /// Custom or override state names set via Klipper macros (`lighting_set_state`) or agent actions.
    pub manual_states: BTreeSet<String>,
}

impl PrinterStatus {
    /// Returns the set of currently active state names (automatic Klipper states + manual overrides).
    pub fn active_states(&self) -> BTreeSet<String> {
        let mut active = self.manual_states.clone();
        if !self.klippy_connected {
            active.insert("disconnected".into());
            return active;
        }
        if self.klippy_shutdown || self.print_state.as_deref() == Some("error") {
            active.insert("error".into());
        }
        if self.is_paused || self.print_state.as_deref() == Some("paused") {
            active.insert("paused".into());
        }
        match self.print_state.as_deref() {
            Some("printing") => {
                active.insert("printing".into());
            }
            Some("complete") => {
                active.insert("complete".into());
                active.insert("done".into());
            }
            Some("cancelled") => {
                active.insert("cancelled".into());
            }
            _ => {}
        }
        if self.is_heating() {
            active.insert("heating".into());
        }
        match self.idle_state.as_deref() {
            Some("Printing") => {
                active.insert("busy".into());
            }
            Some("Ready") if !self.klippy_shutdown => {
                active.insert("ready".into());
                active.insert("idle".into());
            }
            Some("Idle") if !self.klippy_shutdown => {
                active.insert("standby".into());
            }
            _ => {}
        }
        active
    }

    /// Clears Klippy-derived state on disconnect while keeping manual state overrides intact?
    /// On disconnect we clear readings, print/idle/progress state, and mark disconnected.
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

/// Resolves which animations should currently run on `controller` given `active_states`.
///
/// - When `[lighting.state.*]` is empty (Stage 1 style), all animations targeting `controller` run.
/// - When `[lighting.state.*]` is configured, states are checked from highest priority to lowest;
///   for each target (`<controller>` or `<controller>.<segment>`), the highest-priority active state
///   that specifies an animation for that target wins it.
pub fn resolve_controller_animations<'a>(
    cfg: &'a LightingConfig,
    controller: &str,
    active_states: &BTreeSet<String>,
) -> Vec<&'a AnimationConfig> {
    if cfg.states.is_empty() {
        return cfg.animations.values().filter(|a| a.target.controller == controller).collect();
    }

    let mut claimed: BTreeSet<&Target> = BTreeSet::new();
    let mut selected = Vec::new();
    for state in &cfg.states {
        if !active_states.contains(&state.name) {
            continue;
        }
        for anim_name in &state.animations {
            let Some(anim) = cfg.animations.get(anim_name) else {
                continue;
            };
            if anim.target.controller != controller {
                continue;
            }
            if claimed.insert(&anim.target) {
                selected.push(anim);
            }
        }
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_toml_file;

    #[test]
    fn derives_active_states_from_klipper_status() {
        let mut st = PrinterStatus::default();
        assert!(st.active_states().contains("disconnected"));

        st.klippy_connected = true;
        st.idle_state = Some("Ready".into());
        assert!(st.active_states().contains("ready"));
        assert!(st.active_states().contains("idle"));

        st.readings.insert("heater_bed".into(), SensorReading { temperature: 30.0, target: Some(60.0) });
        assert!(st.active_states().contains("heating"));

        st.print_state = Some("printing".into());
        assert!(st.active_states().contains("printing"));

        st.klippy_shutdown = true;
        let active = st.active_states();
        assert!(active.contains("error"));
        assert!(!active.contains("ready"));
    }

    #[test]
    fn arbitrates_highest_priority_state_per_target() {
        let toml = r##"
[lighting.controller.case]
host = "192.168.1.50"
segments = { bar = [0, 10], logo = [10, 14] }

[lighting.animation.idle_logo]
target = "case.logo"
type = "solid"
color = "#0044ff"

[lighting.animation.heat_bar]
target = "case.bar"
type = "thermometer"
heater = "heater_bed"

[lighting.animation.print_bar]
target = "case.bar"
type = "progress"

[lighting.animation.error_logo]
target = "case.logo"
type = "blink"
color = "#ff0000"

[lighting.state.error]
priority = 100
animations = ["error_logo"]

[lighting.state.heating]
priority = 60
animations = ["heat_bar"]

[lighting.state.printing]
priority = 50
animations = ["print_bar"]

[lighting.state.ready]
priority = 10
animations = ["idle_logo"]
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");

        let mut st = PrinterStatus { klippy_connected: true, idle_state: Some("Ready".into()), ..Default::default() };
        let names = |s: &PrinterStatus| -> Vec<String> {
            resolve_controller_animations(&cfg, "case", &s.active_states())
                .into_iter()
                .map(|a| a.name.clone())
                .collect()
        };
        assert_eq!(names(&st), vec!["idle_logo"]);

        // Heating + ready: heating claims case.bar, ready keeps case.logo.
        st.readings.insert("heater_bed".into(), SensorReading { temperature: 35.0, target: Some(60.0) });
        assert_eq!(names(&st), vec!["heat_bar", "idle_logo"]);

        // Printing + heating: heating (60) outranks printing (50) for case.bar until bed reaches target.
        st.print_state = Some("printing".into());
        assert_eq!(names(&st), vec!["heat_bar", "idle_logo"]);

        // Bed reaches target -> heating clears, printing takes over case.bar.
        st.readings.insert("heater_bed".into(), SensorReading { temperature: 60.0, target: Some(60.0) });
        assert_eq!(names(&st), vec!["print_bar", "idle_logo"]);

        // Error claims case.logo over ready, while printing keeps case.bar.
        st.klippy_shutdown = true;
        assert_eq!(names(&st), vec!["error_logo", "print_bar"]);
    }
}
