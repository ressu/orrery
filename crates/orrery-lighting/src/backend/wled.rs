//! Stock WLED (0.15.x) HTTP JSON backend.
//!
//! Stage 1 performs live RAM deployment via `POST /json/state` only (never writing presets or
//! `/json/cfg` to flash). Effect IDs are resolved dynamically from `GET /json/eff`.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::animation::ThermometerFrame;
use crate::config::{AnimationConfig, AnimationKind, ControllerConfig, SegmentBounds};

/// WLED built-in effect used to render a 1D thermometer bar.
pub const PERCENT_EFFECT_NAME: &str = "Percent";

/// Subset of `GET /json/info` needed to validate segment bounds and log controller info.
#[derive(Debug, Clone, Deserialize)]
pub struct WledInfo {
    pub leds: WledLedsInfo,
    #[serde(default)]
    pub ver: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WledLedsInfo {
    pub count: u16,
    #[serde(default)]
    pub maxseg: Option<u16>,
}

/// One animation resolved to concrete WLED segment coordinates on a controller.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundSegment {
    pub seg_id: u16,
    pub animation_name: String,
    pub bounds: SegmentBounds,
    pub brightness: u8,
    pub reverse: bool,
    pub transition_ds: u16,
}

/// HTTP client for a single WLED controller on the local network.
pub struct WledClient {
    base_url: String,
    http: reqwest::Client,
}

impl WledClient {
    pub fn new(controller: &ControllerConfig) -> Result<Self, String> {
        // WLED uses plain HTTP, but when Cargo builds the workspace together reqwest inherits
        // `rustls-no-provider` from other agents and panics without a default crypto provider.
        static PROVIDER: std::sync::Once = std::sync::Once::new();
        PROVIDER.call_once(|| {
            let _ = rustls::crypto::CryptoProvider::install_default(rustls_rustcrypto::provider());
        });
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| format!("can't create HTTP client: {e}"))?;
        Ok(Self { base_url: controller.http_base_url(), http })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn fetch_info(&self) -> Result<WledInfo, String> {
        let url = format!("{}/json/info", self.base_url);
        let resp = self.http.get(&url).send().await.map_err(|e| format!("GET /json/info failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("GET /json/info returned HTTP {}", resp.status()));
        }
        resp.json::<WledInfo>().await.map_err(|e| format!("invalid /json/info JSON: {e}"))
    }

    pub async fn fetch_effects(&self) -> Result<Vec<String>, String> {
        let url = format!("{}/json/eff", self.base_url);
        let resp = self.http.get(&url).send().await.map_err(|e| format!("GET /json/eff failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("GET /json/eff returned HTTP {}", resp.status()));
        }
        resp.json::<Vec<String>>().await.map_err(|e| format!("invalid /json/eff JSON: {e}"))
    }

    pub async fn post_state(&self, state: &Value) -> Result<(), String> {
        let url = format!("{}/json/state", self.base_url);
        let resp =
            self.http.post(&url).json(state).send().await.map_err(|e| format!("POST /json/state failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("POST /json/state returned HTTP {}", resp.status()));
        }
        Ok(())
    }
}

/// Resolves an effect name (case-insensitively) against WLED's `/json/eff` list.
pub fn find_effect_id(effects: &[String], name: &str) -> Option<u16> {
    effects.iter().position(|e| e.eq_ignore_ascii_case(name)).and_then(|i| u16::try_from(i).ok())
}

/// Converts human-readable brightness (`0..=100%`) to WLED's `0..=255` scale.
pub fn brightness_to_wled(percent: u8) -> u8 {
    let clamped = u16::from(percent.min(100));
    ((clamped * 255 + 50) / 100) as u8
}

/// Converts transition duration in seconds to WLED deciseconds (`tt`).
pub fn transition_to_deciseconds(secs: f64) -> u16 {
    (secs.clamp(0.0, 6553.5) * 10.0).round() as u16
}

/// Resolves a controller's animations into concrete WLED segments, checking `leds.count` and
/// `leds.maxseg` and returning any non-fatal warnings alongside the bound segments.
pub fn bind_segments(
    controller: &ControllerConfig,
    animations: &[&AnimationConfig],
    info: &WledInfo,
) -> (Vec<BoundSegment>, Vec<String>) {
    let mut bound = Vec::new();
    let mut warnings = Vec::new();
    let max_segments = info.leds.maxseg.map(usize::from);

    for anim in animations {
        if let Some(limit) = max_segments
            && bound.len() >= limit
        {
            warnings.push(format!(
                "Lighting controller {}: animation {:?} skipped because controller supports at most {limit} segments",
                controller.name, anim.name
            ));
            continue;
        }
        let raw_bounds = match &anim.target.segment {
            Some(seg_name) => match controller.segments.get(seg_name) {
                Some(&b) => b,
                None => continue,
            },
            None => {
                if info.leds.count == 0 {
                    warnings.push(format!(
                        "Lighting controller {}: reports 0 LEDs, skipping animation {:?}",
                        controller.name, anim.name
                    ));
                    continue;
                }
                SegmentBounds { start: 0, stop: info.leds.count }
            }
        };
        if raw_bounds.start >= info.leds.count {
            warnings.push(format!(
                "Lighting controller {}: animation {:?} starts at LED {}, beyond controller's {} LEDs",
                controller.name, anim.name, raw_bounds.start, info.leds.count
            ));
            continue;
        }
        let bounds = if raw_bounds.stop > info.leds.count {
            warnings.push(format!(
                "Lighting controller {}: animation {:?} stops at LED {}, clamping to controller's {} LEDs",
                controller.name, anim.name, raw_bounds.stop, info.leds.count
            ));
            SegmentBounds { start: raw_bounds.start, stop: info.leds.count }
        } else {
            raw_bounds
        };

        let AnimationKind::Thermometer(t) = &anim.kind;
        bound.push(BoundSegment {
            seg_id: bound.len() as u16,
            animation_name: anim.name.clone(),
            bounds,
            brightness: brightness_to_wled(t.brightness),
            reverse: t.reverse,
            transition_ds: transition_to_deciseconds(t.transition_secs),
        });
    }
    (bound, warnings)
}

/// Builds the full RAM deployment payload sent on connect/reconnect.
///
/// Uses `o1: true` ("One color" on WLED's `Percent` effect) so `col[0]` controls the active bar
/// color and `col[1]` stays strictly the unfilled `background` without palette bleed.
pub fn build_deploy_state(percent_fx: u16, segments: &[BoundSegment], frames: &[ThermometerFrame]) -> Value {
    let tt = segments.iter().map(|s| s.transition_ds).max().unwrap_or(5);
    let segs: Vec<Value> = segments
        .iter()
        .zip(frames)
        .map(|(s, f)| {
            json!({
                "id": s.seg_id,
                "n": s.animation_name,
                "start": s.bounds.start,
                "stop": s.bounds.stop,
                "grp": 1,
                "spc": 0,
                "of": 0,
                "frz": false,
                "mi": false,
                "rev": s.reverse,
                "on": true,
                "bri": s.brightness,
                "fx": percent_fx,
                "pal": 0,
                "ix": f.percent,
                "o1": true,
                "col": [f.color.as_array(), f.background.as_array(), [0, 0, 0]],
            })
        })
        .collect();
    json!({
        "on": true,
        "bri": 255,
        "tt": tt,
        "seg": segs,
    })
}

/// Builds a minimal incremental `POST /json/state` update containing only changed segments.
/// Returns `None` when every segment matches the last deployed frame.
pub fn build_delta_state(
    segments: &[BoundSegment],
    previous: &[ThermometerFrame],
    current: &[ThermometerFrame],
) -> Option<Value> {
    let mut changed = Vec::new();
    let mut tt = 0u16;
    for ((seg, prev), cur) in segments.iter().zip(previous).zip(current) {
        if prev == cur {
            continue;
        }
        tt = tt.max(seg.transition_ds);
        changed.push(json!({
            "id": seg.seg_id,
            "ix": cur.percent,
            "col": [cur.color.as_array(), cur.background.as_array()],
        }));
    }
    if changed.is_empty() {
        return None;
    }
    Some(json!({
        "tt": tt,
        "seg": changed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Color, parse_toml_file};

    #[test]
    fn maps_units_and_resolves_effect_id() {
        assert_eq!(brightness_to_wled(0), 0);
        assert_eq!(brightness_to_wled(50), 128);
        assert_eq!(brightness_to_wled(100), 255);
        assert_eq!(transition_to_deciseconds(0.0), 0);
        assert_eq!(transition_to_deciseconds(0.5), 5);
        assert_eq!(transition_to_deciseconds(1.25), 13);

        let effs = vec!["Solid".into(), "Blink".into(), "Percent".into()];
        assert_eq!(find_effect_id(&effs, "Percent"), Some(2));
        assert_eq!(find_effect_id(&effs, "percent"), Some(2));
        assert_eq!(find_effect_id(&effs, "Missing"), None);
    }

    #[test]
    fn builds_deploy_and_delta_payloads() {
        let toml = r#"
[lighting.controller.case]
host = "192.168.1.50"
segments = { bed = [0, 10], hotend = [10, 25] }

[lighting.animation.bed_temp]
target = "case.bed"
type = "thermometer"
heater = "heater_bed"
brightness = 50
transition = 0.5

[lighting.animation.hotend_temp]
target = "case.hotend"
type = "thermometer"
heater = "extruder"
"#;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty());
        let ctrl = &cfg.controllers["case"];
        let anims: Vec<&AnimationConfig> = cfg.animations.iter().collect();
        let info = WledInfo { leds: WledLedsInfo { count: 20, maxseg: Some(16) }, ver: Some("0.15.0".into()) };
        let (bound, bind_warnings) = bind_segments(ctrl, &anims, &info);
        assert_eq!(bound.len(), 2);
        assert_eq!(bound[1].bounds, SegmentBounds { start: 10, stop: 20 }); // clamped
        assert_eq!(bind_warnings.len(), 1);
        assert!(bind_warnings[0].contains("clamping to controller's 20 LEDs"));

        let f0 = ThermometerFrame { percent: 0, color: Color::DEFAULT_COOL, background: Color::BLACK };
        let f1 = ThermometerFrame { percent: 50, color: Color::new(128, 68, 128), background: Color::BLACK };

        let deploy = build_deploy_state(98, &bound, &[f0, f0]);
        assert_eq!(deploy["on"], true);
        assert_eq!(deploy["bri"], 255);
        assert_eq!(deploy["tt"], 5);
        assert_eq!(deploy["seg"][0]["fx"], 98);
        assert_eq!(deploy["seg"][0]["pal"], 0);
        assert_eq!(deploy["seg"][0]["o1"], true);
        assert_eq!(deploy["seg"][0]["bri"], 128);
        assert_eq!(deploy["seg"][0]["ix"], 0);
        assert!(deploy.get("psave").is_none());

        assert!(build_delta_state(&bound, &[f0, f0], &[f0, f0]).is_none());
        let delta = build_delta_state(&bound, &[f0, f0], &[f1, f0]).unwrap();
        assert_eq!(delta["seg"].as_array().unwrap().len(), 1);
        assert_eq!(delta["seg"][0]["id"], 0);
        assert_eq!(delta["seg"][0]["ix"], 50);
    }
}
