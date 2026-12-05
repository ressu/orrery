//! Stock WLED (0.15.x) HTTP JSON backend.
//!
//! Stage 1/2 perform live RAM deployment via `POST /json/state` only (never writing presets or
//! `/json/cfg` to flash). Bar animations (`thermometer`, `progress`) use `seg[].i` range triples
//! for flicker-free O(1) updates; animated effects (`breathe`, `blink`, `chase`, `scanner`,
//! `rainbow`, `wled`) resolve effect and palette names dynamically via `GET /json/eff` and
//! `GET /json/pal`.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::animation::{EffectFrame, EffectSpeed, RenderedFrame};
use crate::config::{AppliedAnimation, Color, ControllerConfig, SegmentBounds, Target};

/// Subset of `GET /json/info` needed to validate segment bounds and log controller info.
#[derive(Debug, Clone, Deserialize)]
pub struct WledInfo {
    pub leds: WledLedsInfo,
    #[serde(default)]
    pub ver: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WledLedsInfo {
    pub count: u16,
    #[serde(default)]
    pub maxseg: Option<u16>,
    #[serde(default)]
    pub bootps: Option<u16>,
}

/// Cached WLED capability tables fetched from a controller on connect.
#[derive(Debug, Clone)]
pub struct WledCapabilities {
    pub info: WledInfo,
    pub effects: Vec<String>,
    pub palettes: Vec<String>,
}

/// One animation resolved to concrete WLED segment coordinates on a controller.
#[derive(Debug, Clone, PartialEq, Eq)]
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
    pub fn from_base_url(base_url: impl Into<String>) -> Result<Self, String> {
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
        Ok(Self { base_url: base_url.into(), http })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn fetch_info(&self) -> Result<WledInfo, String> {
        self.get_json("/json/info").await
    }

    pub async fn fetch_effects(&self) -> Result<Vec<String>, String> {
        self.get_json("/json/eff").await
    }

    pub async fn fetch_palettes(&self) -> Result<Vec<String>, String> {
        self.get_json("/json/pal").await
    }

    pub async fn fetch_capabilities(&self) -> Result<WledCapabilities, String> {
        let info = self.fetch_info().await?;
        let effects = self.fetch_effects().await?;
        let palettes = self.fetch_palettes().await?;
        Ok(WledCapabilities { info, effects, palettes })
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T, String> {
        let url = format!("{}{path}", self.base_url);
        let resp = self.http.get(&url).send().await.map_err(|e| format!("GET {path} failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("GET {path} returned HTTP {}", resp.status()));
        }
        resp.json::<T>().await.map_err(|e| format!("invalid {path} JSON: {e}"))
    }

    pub async fn post_state(&self, state: &Value) -> Result<(), String> {
        self.post_json("/json/state", state).await
    }

    pub async fn post_cfg(&self, cfg: &Value) -> Result<(), String> {
        self.post_json("/json/cfg", cfg).await
    }

    pub async fn fetch_presets(&self) -> Result<Value, String> {
        let url = format!("{}/presets.json", self.base_url);
        let resp = self.http.get(&url).send().await.map_err(|e| format!("GET /presets.json failed: {e}"))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(json!({}));
        }
        if !resp.status().is_success() {
            return Err(format!("GET /presets.json returned HTTP {}", resp.status()));
        }
        resp.json::<Value>().await.map_err(|e| format!("invalid /presets.json JSON: {e}"))
    }

    async fn post_json(&self, path: &str, body: &Value) -> Result<(), String> {
        let url = format!("{}{path}", self.base_url);
        let resp = self.http.post(&url).json(body).send().await.map_err(|e| format!("POST {path} failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("POST {path} returned HTTP {}", resp.status()));
        }
        Ok(())
    }
}

/// Computes a deterministic tag (`orrery:<16-hex>`) for a rendered preset payload so WLED flash is
/// only written when the preset contents actually change.
pub fn preset_tag(payload: &Value) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in payload.to_string().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("orrery:{hash:016x}")
}

/// Checks whether `/presets.json` already holds `tag` at `slot`.
pub fn preset_matches_tag(presets: &Value, slot: u8, tag: &str) -> bool {
    presets.get(slot.to_string()).and_then(|entry| entry.get("n")).and_then(Value::as_str) == Some(tag)
}

/// Resolves a name (case-insensitively) against WLED's `/json/eff` or `/json/pal` list.
pub fn find_by_name(list: &[String], name: &str) -> Option<u16> {
    list.iter().position(|e| e.eq_ignore_ascii_case(name)).and_then(|i| u16::try_from(i).ok())
}

/// Converts a `0..=100%` human-readable parameter to WLED's `0..=255` scale.
pub fn percent_to_wled_byte(percent: u8) -> u8 {
    let clamped = u16::from(percent.min(100));
    ((clamped * 255 + 50) / 100) as u8
}

/// Maximum animation cycle period WLED's `sx` byte can approximate.
pub const MAX_WLED_PERIOD_SECS: f64 = 10.0;
const MIN_WLED_PERIOD_SECS: f64 = 0.2;

/// Maps a cycle `period_secs` to WLED's `0..=255` `sx` byte, warning and clamping if `period_secs`
/// exceeds [`MAX_WLED_PERIOD_SECS`].
pub fn period_to_wled_byte(period_secs: f64, anim_name: &str, warnings: &mut Vec<String>) -> u8 {
    if period_secs > MAX_WLED_PERIOD_SECS {
        let actual = orrery_agent::duration::format_duration(Duration::from_secs_f64(period_secs));
        let limit = orrery_agent::duration::format_duration(Duration::from_secs_f64(MAX_WLED_PERIOD_SECS));
        warnings.push(format!(
            "Lighting animation {anim_name:?}: period {actual} exceeds WLED's {limit} maximum; limiting to {limit}",
        ));
    }
    let clamped = period_secs.clamp(MIN_WLED_PERIOD_SECS, MAX_WLED_PERIOD_SECS);
    let t = (MAX_WLED_PERIOD_SECS - clamped) / (MAX_WLED_PERIOD_SECS - MIN_WLED_PERIOD_SECS);
    (t * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Converts transition duration in seconds to WLED deciseconds (`tt`).
pub fn transition_to_deciseconds(secs: f64) -> u16 {
    (secs.clamp(0.0, 6553.5) * 10.0).round() as u16
}

/// Passes frames through unchanged; `Bar` frames use `fill_milli` (`0..=1000`) directly for
/// smooth leading-edge LED fade-ins.
pub fn quantize_frames(_segments: &[BoundSegment], frames: &[RenderedFrame]) -> Vec<RenderedFrame> {
    frames.to_vec()
}

/// Resolves a controller's active target bindings into concrete WLED segments, checking
/// `leds.count` and `leds.maxseg` and returning any non-fatal warnings alongside the bound segments.
pub fn bind_segments(
    controller: &ControllerConfig,
    bindings: &[(&Target, &AppliedAnimation)],
    info: &WledInfo,
) -> (Vec<BoundSegment>, Vec<String>) {
    let mut bound = Vec::new();
    let mut warnings = Vec::new();
    let max_segments = info.leds.maxseg.map(usize::from);

    for (target, applied) in bindings {
        if let Some(limit) = max_segments
            && bound.len() >= limit
        {
            warnings.push(format!(
                "Lighting controller {}: animation {:?} skipped because controller supports at most {limit} segments",
                controller.name, applied.label
            ));
            continue;
        }
        let raw_bounds = match &target.segment {
            Some(seg_name) => match controller.segments.get(seg_name) {
                Some(&b) => b,
                None => continue,
            },
            None => {
                if info.leds.count == 0 {
                    warnings.push(format!(
                        "Lighting controller {}: reports 0 LEDs, skipping animation {:?}",
                        controller.name, applied.label
                    ));
                    continue;
                }
                SegmentBounds { start: 0, stop: info.leds.count }
            }
        };
        if raw_bounds.start >= info.leds.count {
            warnings.push(format!(
                "Lighting controller {}: animation {:?} starts at LED {}, beyond controller's {} LEDs",
                controller.name, applied.label, raw_bounds.start, info.leds.count
            ));
            continue;
        }
        let bounds = if raw_bounds.stop > info.leds.count {
            warnings.push(format!(
                "Lighting controller {}: animation {:?} stops at LED {}, clamping to controller's {} LEDs",
                controller.name, applied.label, raw_bounds.stop, info.leds.count
            ));
            SegmentBounds { start: raw_bounds.start, stop: info.leds.count }
        } else {
            raw_bounds
        };

        bound.push(BoundSegment {
            seg_id: bound.len() as u16,
            animation_name: applied.label.clone(),
            bounds,
            brightness: percent_to_wled_byte(applied.brightness),
            reverse: applied.reverse,
            transition_ds: transition_to_deciseconds(applied.transition_secs),
        });
    }
    (bound, warnings)
}

/// Builds WLED `seg[].i` range triples (`[start, stop, [r, g, b], ...]`) for a 1D bar of `len`
/// LEDs filled to `fill_milli` (`0..=1000`), with a smooth leading-edge fade-in on the partial LED.
fn bar_ranges(seg: &BoundSegment, fill_milli: u16, color: Color, background: Color) -> Vec<Value> {
    let len = seg.bounds.stop.saturating_sub(seg.bounds.start);
    if len == 0 {
        return Vec::new();
    }
    let clamped = u32::from(fill_milli.min(1000));
    let exact = clamped * u32::from(len);
    let full = (exact / 1000) as u16;
    let rem = (exact % 1000) as f64 / 1000.0;
    let edge = if full < len && rem > 0.0 {
        let mixed = Color::interpolate(&[background, color], rem);
        (mixed != background).then_some(mixed)
    } else {
        None
    };

    let fg = json!(color.as_array());
    let bg = json!(background.as_array());
    let mut out = Vec::with_capacity(9);

    if !seg.reverse {
        if full > 0 {
            out.extend([json!(0), json!(full), fg]);
        }
        let mut cursor = full;
        if let Some(edge_color) = edge {
            out.extend([json!(cursor), json!(cursor + 1), json!(edge_color.as_array())]);
            cursor += 1;
        }
        if cursor < len {
            out.extend([json!(cursor), json!(len), bg]);
        }
    } else {
        let fg_start = len - full;
        let bg_end = if edge.is_some() { fg_start - 1 } else { fg_start };
        if bg_end > 0 {
            out.extend([json!(0), json!(bg_end), bg]);
        }
        if let Some(edge_color) = edge {
            out.extend([json!(bg_end), json!(fg_start), json!(edge_color.as_array())]);
        }
        if full > 0 {
            out.extend([json!(fg_start), json!(len), fg]);
        }
    }
    out
}

fn build_effect_fields(
    seg_obj: &mut Map<String, Value>,
    seg: &BoundSegment,
    eff: &EffectFrame,
    caps: &WledCapabilities,
    warnings: &mut Vec<String>,
) {
    let fx = match find_by_name(&caps.effects, &eff.effect_name) {
        Some(id) => id,
        None => {
            warnings.push(format!(
                "Lighting animation {:?}: WLED firmware has no effect {:?}; falling back to Solid",
                seg.animation_name, eff.effect_name
            ));
            0
        }
    };
    let pal = match &eff.palette_name {
        None => 0,
        Some(name) => match find_by_name(&caps.palettes, name) {
            Some(id) => id,
            None => {
                warnings.push(format!(
                    "Lighting animation {:?}: WLED firmware has no palette {name:?}; using Default",
                    seg.animation_name
                ));
                0
            }
        },
    };
    seg_obj.insert("rev".into(), json!(seg.reverse));
    seg_obj.insert("fx".into(), json!(fx));
    seg_obj.insert("pal".into(), json!(pal));
    let sx = match &eff.speed {
        Some(EffectSpeed::PeriodSecs(p)) => period_to_wled_byte(*p, &seg.animation_name, warnings),
        Some(EffectSpeed::Percent(pct)) => percent_to_wled_byte(*pct),
        None => percent_to_wled_byte(50),
    };
    seg_obj.insert("sx".into(), json!(sx));
    seg_obj.insert("ix".into(), json!(percent_to_wled_byte(eff.intensity.unwrap_or(50))));
    seg_obj.insert("o1".into(), json!(eff.option_1.unwrap_or(false)));
    if !eff.colors.is_empty() {
        let mut cols: Vec<[u8; 3]> = eff.colors.iter().take(3).map(|c| c.as_array()).collect();
        while cols.len() < 3 {
            cols.push([0, 0, 0]);
        }
        seg_obj.insert("col".into(), json!(cols));
    }
}

/// Builds a full RAM deployment payload sent on connect or whenever the active segment layout
/// changes (e.g. a printer state transition). Turns off any trailing segment IDs up to
/// `prev_segment_count` that are no longer claimed by the new state.
pub fn build_deploy_state(
    caps: &WledCapabilities,
    segments: &[BoundSegment],
    frames: &[RenderedFrame],
    prev_segment_count: usize,
) -> (Value, Vec<String>) {
    let mut warnings = Vec::new();
    let tt = segments.iter().map(|s| s.transition_ds).max().unwrap_or(5);
    let mut segs: Vec<Value> = segments
        .iter()
        .zip(frames)
        .map(|(s, f)| {
            let mut obj = Map::new();
            obj.insert("id".into(), json!(s.seg_id));
            obj.insert("n".into(), json!(s.animation_name));
            obj.insert("start".into(), json!(s.bounds.start));
            obj.insert("stop".into(), json!(s.bounds.stop));
            obj.insert("grp".into(), json!(1));
            obj.insert("spc".into(), json!(0));
            obj.insert("of".into(), json!(0));
            obj.insert("mi".into(), json!(false));
            obj.insert("on".into(), json!(true));
            obj.insert("bri".into(), json!(s.brightness));
            match f {
                RenderedFrame::Bar { fill_milli, color, background } => {
                    // Do not send `"frz": false` or `"fx"` alongside `"i"`, otherwise WLED can
                    // unfreeze the segment and overwrite the `"i"` pixel buffer with `col[0]`.
                    obj.insert("rev".into(), json!(false));
                    obj.insert("i".into(), Value::Array(bar_ranges(s, *fill_milli, *color, *background)));
                }
                RenderedFrame::Effect(eff) => {
                    obj.insert("frz".into(), json!(false));
                    build_effect_fields(&mut obj, s, eff, caps, &mut warnings);
                }
            }
            Value::Object(obj)
        })
        .collect();

    for extra_id in segments.len()..prev_segment_count {
        segs.push(json!({
            "id": extra_id,
            "on": false,
            "stop": 0,
        }));
    }

    let payload = json!({
        "on": true,
        "bri": 255,
        "tt": tt,
        "seg": segs,
    });
    (payload, warnings)
}

/// Builds a minimal incremental `POST /json/state` update containing only changed segments when
/// the bound segment layout is unchanged. Returns `None` when every segment matches `previous`.
pub fn build_delta_state(
    caps: &WledCapabilities,
    segments: &[BoundSegment],
    previous: &[RenderedFrame],
    current: &[RenderedFrame],
) -> Option<(Value, Vec<String>)> {
    let mut changed = Vec::new();
    let mut warnings = Vec::new();
    let mut tt = 0u16;
    for ((seg, prev), cur) in segments.iter().zip(previous).zip(current) {
        if prev == cur {
            continue;
        }
        tt = tt.max(seg.transition_ds);
        let mut obj = Map::new();
        obj.insert("id".into(), json!(seg.seg_id));
        match cur {
            RenderedFrame::Bar { fill_milli, color, background } => {
                obj.insert("i".into(), Value::Array(bar_ranges(seg, *fill_milli, *color, *background)));
            }
            RenderedFrame::Effect(eff) => {
                build_effect_fields(&mut obj, seg, eff, caps, &mut warnings);
            }
        }
        changed.push(Value::Object(obj));
    }
    if changed.is_empty() {
        return None;
    }
    Some((
        json!({
            "tt": tt,
            "seg": changed,
        }),
        warnings,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Color, parse_toml_file};

    fn test_caps(count: u16) -> WledCapabilities {
        WledCapabilities {
            info: WledInfo {
                leds: WledLedsInfo { count, maxseg: Some(16), bootps: None },
                ver: Some("0.15.1".into()),
                name: None,
            },
            effects: vec!["Solid".into(), "Blink".into(), "Breathe".into(), "Chase".into(), "Scanner".into()],
            palettes: vec!["Default".into(), "Lava".into()],
        }
    }

    #[test]
    fn maps_units_and_interpolates_leading_edge() {
        assert_eq!(percent_to_wled_byte(0), 0);
        assert_eq!(percent_to_wled_byte(50), 128);
        assert_eq!(percent_to_wled_byte(100), 255);
        assert_eq!(transition_to_deciseconds(0.0), 0);
        assert_eq!(transition_to_deciseconds(0.5), 5);
        assert_eq!(transition_to_deciseconds(1.25), 13);

        let seg = BoundSegment {
            seg_id: 0,
            animation_name: "bar".into(),
            bounds: SegmentBounds { start: 0, stop: 7 },
            brightness: 255,
            reverse: false,
            transition_ds: 5,
        };
        // 50% on 7 LEDs = 3.5 LEDs -> 3 full + 1 at 50% + 3 background.
        let ranges = bar_ranges(&seg, 500, Color::new(200, 0, 0), Color::new(0, 0, 20));
        assert_eq!(Value::Array(ranges), json!([0, 3, [200, 0, 0], 3, 4, [100, 0, 10], 4, 7, [0, 0, 20]]));
    }

    #[test]
    fn builds_deploy_and_delta_payloads() {
        let toml = r#"
[lighting.controller.case]
host = "192.168.1.50"
segments = { bed = [0, 10], hotend = [10, 25] }

[lighting.scene.heating]
"case.bed" = { type = "thermometer", heater = "heater_bed", brightness = 50, transition = 0.5 }
"case.hotend" = { type = "thermometer", heater = "extruder" }
"#;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty());
        let ctrl = &cfg.controllers["case"];
        let bindings: Vec<(&Target, &AppliedAnimation)> =
            cfg.scenes["heating"].bindings.iter().map(|b| (&b.target, &b.applied)).collect();
        let caps = test_caps(20);
        let (bound, bind_warnings) = bind_segments(ctrl, &bindings, &caps.info);
        assert_eq!(bound.len(), 2);
        assert_eq!(bound[1].bounds, SegmentBounds { start: 10, stop: 20 });
        assert_eq!(bind_warnings.len(), 1);
        assert!(bind_warnings[0].contains("clamping to controller's 20 LEDs"));

        let f0 = RenderedFrame::Bar { fill_milli: 0, color: Color::DEFAULT_COOL, background: Color::BLACK };
        let f1 = RenderedFrame::Bar { fill_milli: 500, color: Color::new(128, 68, 128), background: Color::BLACK };

        let (deploy, deploy_warnings) = build_deploy_state(&caps, &bound, &[f0.clone(), f0.clone()], 0);
        assert!(deploy_warnings.is_empty());
        assert_eq!(deploy["on"], true);
        assert_eq!(deploy["bri"], 255);
        assert_eq!(deploy["tt"], 5);
        assert_eq!(deploy["seg"][0]["bri"], 128);
        assert_eq!(deploy["seg"][0]["i"], json!([0, 10, [0, 0, 0]]));
        assert!(deploy.get("psave").is_none());

        assert!(build_delta_state(&caps, &bound, &[f0.clone(), f0.clone()], &[f0.clone(), f0.clone()]).is_none());
        let (delta, _) = build_delta_state(&caps, &bound, &[f0.clone(), f0.clone()], &[f1, f0]).unwrap();
        assert_eq!(delta["seg"].as_array().unwrap().len(), 1);
        assert_eq!(delta["seg"][0]["id"], 0);
        assert_eq!(delta["seg"][0]["i"], json!([0, 5, [128, 68, 128], 5, 10, [0, 0, 0]]));
    }

    #[test]
    fn builds_effect_payload_and_clears_unused_segments() {
        let toml = r##"
[lighting.controller.case]
host = "192.168.1.50"
segments = { bar = [0, 10] }

[lighting.scene.scan]
"case.bar" = { type = "scanner", color = "#ff00aa", dual = true, period = 2.0, trail = 40 }
"##;
        let (cfg, _) = parse_toml_file(toml).unwrap();
        let ctrl = &cfg.controllers["case"];
        let bindings: Vec<(&Target, &AppliedAnimation)> =
            cfg.scenes["scan"].bindings.iter().map(|b| (&b.target, &b.applied)).collect();
        let caps = test_caps(10);
        let (bound, _) = bind_segments(ctrl, &bindings, &caps.info);
        let frame = RenderedFrame::Effect(EffectFrame {
            effect_name: "Scanner".into(),
            palette_name: None,
            colors: vec![Color::new(255, 0, 170), Color::BLACK],
            speed: Some(EffectSpeed::PeriodSecs(2.0)),
            intensity: Some(40),
            option_1: Some(true),
        });
        let (deploy, warnings) = build_deploy_state(&caps, &bound, &[frame], 2);
        assert!(warnings.is_empty());
        assert_eq!(deploy["seg"].as_array().unwrap().len(), 2);
        assert_eq!(deploy["seg"][0]["fx"], 4);
        assert_eq!(deploy["seg"][0]["o1"], true);
        assert_eq!(deploy["seg"][0]["sx"], 208);
        assert_eq!(deploy["seg"][0]["ix"], 102);
        assert_eq!(deploy["seg"][1], json!({"id": 1, "on": false, "stop": 0}));

        let mut slow_warnings = Vec::new();
        assert_eq!(period_to_wled_byte(15.0, "slow_blink", &mut slow_warnings), 0);
        assert!(slow_warnings[0].contains("15s exceeds WLED's 10s maximum"));
    }
}
