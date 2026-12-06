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
use crate::config::{
    AppliedAnimation, BackendKind, BarOrientation, Color, ControllerConfig, IconBitmap, SegmentBounds, Target,
    TextAlign, TextScroll,
};
use crate::font::{GLYPH_HEIGHT, GLYPH_SPACING, GLYPH_WIDTH, glyph_3x5, rasterize_text, text_pixel_width};

/// Subset of `GET /json/info` needed to validate segment bounds and log controller info.
#[derive(Debug, Clone, Deserialize)]
pub struct WledInfo {
    pub leds: WledLedsInfo,
    #[serde(default)]
    pub ver: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub struct WledMatrixInfo {
    pub w: u16,
    pub h: u16,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WledLedsInfo {
    pub count: u16,
    #[serde(default)]
    pub maxseg: Option<u16>,
    #[serde(default)]
    pub bootps: Option<u16>,
    #[serde(default)]
    pub matrix: Option<WledMatrixInfo>,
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
    let configured_matrix = match &controller.backend {
        BackendKind::Wled { matrix, .. } => *matrix,
        BackendKind::Klipper { .. } => None,
    };
    if let Some(m) = configured_matrix {
        match info.leds.matrix {
            None => warnings.push(format!(
                "Lighting controller {}: matrix [{}x{}] is configured, but WLED 2D Matrix mode is not enabled in /json/info",
                controller.name, m.width, m.height
            )),
            Some(wm) if wm.w < m.width || wm.h < m.height => warnings.push(format!(
                "Lighting controller {}: configured matrix {}x{} exceeds WLED's {}x{} matrix",
                controller.name, m.width, m.height, wm.w, wm.h
            )),
            Some(_) => {}
        }
    }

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
                if let Some(m) = configured_matrix {
                    let w = info.leds.matrix.map_or(m.width, |wm| wm.w.min(m.width));
                    let h = info.leds.matrix.map_or(m.height, |wm| wm.h.min(m.height));
                    SegmentBounds::rect(0, 0, w, h)
                } else {
                    if info.leds.count == 0 {
                        warnings.push(format!(
                            "Lighting controller {}: reports 0 LEDs, skipping animation {:?}",
                            controller.name, applied.label
                        ));
                        continue;
                    }
                    SegmentBounds::linear(0, info.leds.count)
                }
            }
        };
        let bounds = match raw_bounds {
            SegmentBounds::Linear { start, stop } => {
                if start >= info.leds.count {
                    warnings.push(format!(
                        "Lighting controller {}: animation {:?} starts at LED {}, beyond controller's {} LEDs",
                        controller.name, applied.label, start, info.leds.count
                    ));
                    continue;
                }
                if stop > info.leds.count {
                    warnings.push(format!(
                        "Lighting controller {}: animation {:?} stops at LED {}, limiting to controller's {} LEDs",
                        controller.name, applied.label, stop, info.leds.count
                    ));
                    SegmentBounds::linear(start, info.leds.count)
                } else {
                    raw_bounds
                }
            }
            SegmentBounds::Rect { x0, y0, x1, y1 } => {
                let (max_w, max_h) = match (configured_matrix, info.leds.matrix) {
                    (_, Some(wm)) => (wm.w, wm.h),
                    (Some(m), None) => (m.width, m.height),
                    (None, None) => (x1, y1),
                };
                if x0 >= max_w || y0 >= max_h {
                    warnings.push(format!(
                        "Lighting controller {}: 2D segment {:?} starts at ({x0}, {y0}), outside {}x{} matrix",
                        controller.name, applied.label, max_w, max_h
                    ));
                    continue;
                }
                let cx1 = x1.min(max_w);
                let cy1 = y1.min(max_h);
                if cx1 != x1 || cy1 != y1 {
                    warnings.push(format!(
                        "Lighting controller {}: 2D segment {:?} [{x0}, {y0}, {x1}, {y1}] exceeds {}x{} matrix; limiting to [{x0}, {y0}, {cx1}, {cy1}]",
                        controller.name, applied.label, max_w, max_h
                    ));
                }
                SegmentBounds::rect(x0, y0, cx1, cy1)
            }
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
fn bar_ranges(
    seg: &BoundSegment,
    fill_milli: u16,
    color: Color,
    background: Color,
    orientation: Option<BarOrientation>,
) -> Vec<Value> {
    match seg.bounds {
        SegmentBounds::Linear { start, stop } => {
            bar_ranges_1d(stop.saturating_sub(start), seg.reverse, fill_milli, color, background)
        }
        SegmentBounds::Rect { x0, y0, x1, y1 } => {
            let w = x1.saturating_sub(x0);
            let h = y1.saturating_sub(y0);
            if w == 0 || h == 0 {
                return Vec::new();
            }
            let horizontal = match orientation {
                Some(BarOrientation::Horizontal) => true,
                Some(BarOrientation::Vertical) => false,
                None => w >= h,
            };
            if horizontal {
                let row_runs = bar_ranges_1d_runs(w, seg.reverse, fill_milli, color, background);
                let mut out = Vec::with_capacity(row_runs.len() * usize::from(h) * 3);
                for row in 0..h {
                    let offset = row * w;
                    for (c0, c1, col) in &row_runs {
                        out.extend([json!(offset + c0), json!(offset + c1), json!(col.as_array())]);
                    }
                }
                out
            } else {
                // Vertical 2D bars fill from bottom to top by default (`!seg.reverse`).
                let col_runs = bar_ranges_1d_runs(h, !seg.reverse, fill_milli, color, background);
                let mut out = Vec::with_capacity(col_runs.len() * 3);
                for (r0, r1, col) in col_runs {
                    out.extend([json!(r0 * w), json!(r1 * w), json!(col.as_array())]);
                }
                out
            }
        }
    }
}

/// Run-length encodes a flat LED buffer into WLED `seg[].i` triples (`[start, stop, [r, g, b], ...]`).
pub fn encode_pixel_runs(pixels: &[Color]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < pixels.len() {
        let col = pixels[idx];
        let mut end = idx + 1;
        while end < pixels.len() && pixels[end] == col {
            end += 1;
        }
        out.extend([json!(idx), json!(end), json!(col.as_array())]);
        idx = end;
    }
    out
}

/// Rasterizes a monochrome `IconBitmap` centered inside a `width × height` pixel buffer.
pub fn rasterize_icon(width: u16, height: u16, bitmap: &IconBitmap, color: Color, background: Color) -> Vec<Color> {
    let w = usize::from(width);
    let h = usize::from(height);
    let mut out = vec![background; w * h];
    if w == 0 || h == 0 || bitmap.width == 0 || bitmap.height == 0 {
        return out;
    }
    let bw = usize::from(bitmap.width);
    let bh = usize::from(bitmap.height);
    let dst_x0 = w.saturating_sub(bw) / 2;
    let dst_y0 = h.saturating_sub(bh) / 2;
    let src_x0 = bw.saturating_sub(w) / 2;
    let src_y0 = bh.saturating_sub(h) / 2;
    let copy_w = w.min(bw);
    let copy_h = h.min(bh);

    for dy in 0..copy_h {
        let sy = src_y0 + dy;
        let ty = dst_y0 + dy;
        for dx in 0..copy_w {
            let sx = src_x0 + dx;
            let tx = dst_x0 + dx;
            if bitmap.pixels[sy * bw + sx] {
                out[ty * w + tx] = color;
            }
        }
    }
    out
}

fn icon_ranges(
    seg: &BoundSegment,
    bitmap: &IconBitmap,
    color: Color,
    background: Color,
    warnings: &mut Vec<String>,
) -> Vec<Value> {
    match seg.bounds {
        SegmentBounds::Rect { x0, y0, x1, y1 } => {
            let pixels = rasterize_icon(x1.saturating_sub(x0), y1.saturating_sub(y0), bitmap, color, background);
            encode_pixel_runs(&pixels)
        }
        SegmentBounds::Linear { .. } => {
            warnings.push(format!(
                "Lighting animation {:?}: icon animation requires a 2D matrix segment",
                seg.animation_name
            ));
            Vec::new()
        }
    }
}

struct TextRender<'a> {
    text: &'a str,
    color: Color,
    background: Color,
    scroll: TextScroll,
    align: TextAlign,
    period_secs: f64,
}

fn apply_text_fields(
    obj: &mut Map<String, Value>,
    seg: &BoundSegment,
    t: TextRender<'_>,
    caps: &WledCapabilities,
    warnings: &mut Vec<String>,
    is_deploy: bool,
) {
    let SegmentBounds::Rect { x0, y0, x1, y1 } = seg.bounds else {
        warnings
            .push(format!("Lighting animation {:?}: text animation requires a 2D matrix segment", seg.animation_name));
        return;
    };
    let w = x1.saturating_sub(x0);
    let h = y1.saturating_sub(y0);
    let should_scroll = match t.scroll {
        TextScroll::Always => true,
        TextScroll::Never => false,
        TextScroll::Auto => text_pixel_width(t.text) > w,
    };

    if should_scroll {
        obj.insert("frz".into(), json!(false));
        obj.insert("n".into(), json!(t.text));
        let eff = EffectFrame {
            effect_name: "Scrolling Text".into(),
            palette_name: None,
            colors: vec![t.color, t.background],
            speed: Some(EffectSpeed::PeriodSecs(t.period_secs)),
            intensity: Some(50),
            option_1: None,
        };
        build_effect_fields(obj, seg, &eff, caps, warnings);
    } else {
        if is_deploy {
            obj.insert("rev".into(), json!(false));
        }
        let pixels = rasterize_text(w, h, t.text, t.color, t.background, t.align);
        obj.insert("i".into(), Value::Array(encode_pixel_runs(&pixels)));
    }
}

fn bar_graph_ranges(
    seg: &BoundSegment,
    bars: &[(u16, Color)],
    background: Color,
    warnings: &mut Vec<String>,
) -> Vec<Value> {
    let SegmentBounds::Rect { x0, y0, x1, y1 } = seg.bounds else {
        warnings.push(format!(
            "Lighting animation {:?}: bar_graph animation requires a 2D matrix segment",
            seg.animation_name
        ));
        return Vec::new();
    };
    let w = usize::from(x1.saturating_sub(x0));
    let h_u16 = y1.saturating_sub(y0);
    let h = usize::from(h_u16);
    if w == 0 || h == 0 || bars.is_empty() {
        return Vec::new();
    }

    let mut pixels = vec![background; w * h];
    let n = bars.len();
    for (i, &(fill_milli, color)) in bars.iter().enumerate() {
        let cx0 = (i * w) / n;
        let cx1 = ((i + 1) * w) / n;
        if cx0 >= cx1 {
            continue;
        }
        let col_runs = bar_ranges_1d_runs(h_u16, !seg.reverse, fill_milli, color, background);
        for (r0, r1, col) in col_runs {
            for r in usize::from(r0)..usize::from(r1) {
                for x in cx0..cx1 {
                    pixels[r * w + x] = col;
                }
            }
        }
    }
    encode_pixel_runs(&pixels)
}

fn homing_axes_ranges(
    seg: &BoundSegment,
    axes: &[(char, Color, bool)],
    background: Color,
    warnings: &mut Vec<String>,
) -> Vec<Value> {
    let SegmentBounds::Rect { x0, y0, x1, y1 } = seg.bounds else {
        warnings.push(format!(
            "Lighting animation {:?}: homing_axes animation requires a 2D matrix segment",
            seg.animation_name
        ));
        return Vec::new();
    };
    let w = usize::from(x1.saturating_sub(x0));
    let h = usize::from(y1.saturating_sub(y0));
    if w == 0 || h == 0 || axes.is_empty() {
        return Vec::new();
    }

    let n = axes.len();
    let gw = usize::from(GLYPH_WIDTH);
    let gh = usize::from(GLYPH_HEIGHT);
    let sp = usize::from(GLYPH_SPACING);
    let spaced_w = (2 * n - 1) * gw + (2 * n - 2) * sp;
    let step = if spaced_w <= w { 2 * (gw + sp) } else { gw + sp };
    let total_w = (n - 1) * step + gw;
    let x_start = (w as isize - total_w as isize) / 2;
    let has_underline = h >= gh + 2 && axes.iter().any(|&(_, _, u)| u);
    let y_start = if has_underline { (h as isize - (gh as isize + 2)) / 2 } else { (h as isize - gh as isize) / 2 };

    let mut pixels = vec![background; w * h];
    for (idx, &(ch, color, underline)) in axes.iter().enumerate() {
        let cx = x_start + (idx * step) as isize;
        let rows = glyph_3x5(ch);
        for (dy, &bits) in rows.iter().enumerate() {
            let py = y_start + dy as isize;
            if py < 0 || py >= h as isize {
                continue;
            }
            for dx in 0..gw {
                let px = cx + dx as isize;
                if px < 0 || px >= w as isize {
                    continue;
                }
                if (bits >> (2 - dx)) & 1 == 1 {
                    pixels[py as usize * w + px as usize] = color;
                }
            }
        }
        if underline && h >= gh + 2 {
            let uy = y_start + gh as isize + 1;
            if uy >= 0 && uy < h as isize {
                for dx in 0..gw {
                    let px = cx + dx as isize;
                    if px >= 0 && px < w as isize {
                        pixels[uy as usize * w + px as usize] = color;
                    }
                }
            }
        }
    }
    encode_pixel_runs(&pixels)
}

fn bar_ranges_1d(len: u16, reverse: bool, fill_milli: u16, color: Color, background: Color) -> Vec<Value> {
    let mut out = Vec::with_capacity(9);
    for (s, e, col) in bar_ranges_1d_runs(len, reverse, fill_milli, color, background) {
        out.extend([json!(s), json!(e), json!(col.as_array())]);
    }
    out
}

fn bar_ranges_1d_runs(
    len: u16,
    reverse: bool,
    fill_milli: u16,
    color: Color,
    background: Color,
) -> Vec<(u16, u16, Color)> {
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

    let mut out = Vec::with_capacity(3);
    if !reverse {
        if full > 0 {
            out.push((0, full, color));
        }
        let mut cursor = full;
        if let Some(edge_color) = edge {
            out.push((cursor, cursor + 1, edge_color));
            cursor += 1;
        }
        if cursor < len {
            out.push((cursor, len, background));
        }
    } else {
        let fg_start = len - full;
        let bg_end = if edge.is_some() { fg_start - 1 } else { fg_start };
        if bg_end > 0 {
            out.push((0, bg_end, background));
        }
        if let Some(edge_color) = edge {
            out.push((bg_end, fg_start, edge_color));
        }
        if full > 0 {
            out.push((fg_start, len, color));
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
    if let Some(RenderedFrame::WledPreset { preset }) = frames.first() {
        return (json!({ "on": true, "tt": tt, "ps": preset }), warnings);
    }
    let mut segs: Vec<Value> = segments
        .iter()
        .zip(frames)
        .map(|(s, f)| {
            let mut obj = Map::new();
            obj.insert("id".into(), json!(s.seg_id));
            obj.insert("n".into(), json!(s.animation_name));
            match s.bounds {
                SegmentBounds::Linear { start, stop } => {
                    obj.insert("start".into(), json!(start));
                    obj.insert("stop".into(), json!(stop));
                }
                SegmentBounds::Rect { x0, y0, x1, y1 } => {
                    obj.insert("start".into(), json!(x0));
                    obj.insert("stop".into(), json!(x1));
                    obj.insert("startY".into(), json!(y0));
                    obj.insert("stopY".into(), json!(y1));
                }
            }
            obj.insert("grp".into(), json!(1));
            obj.insert("spc".into(), json!(0));
            obj.insert("of".into(), json!(0));
            obj.insert("mi".into(), json!(false));
            obj.insert("on".into(), json!(true));
            obj.insert("bri".into(), json!(s.brightness));
            match f {
                RenderedFrame::Bar { fill_milli, color, background, orientation } => {
                    // Do not send `"frz": false` or `"fx"` alongside `"i"`, otherwise WLED can
                    // unfreeze the segment and overwrite the `"i"` pixel buffer with `col[0]`.
                    obj.insert("rev".into(), json!(false));
                    obj.insert("i".into(), Value::Array(bar_ranges(s, *fill_milli, *color, *background, *orientation)));
                }
                RenderedFrame::Icon { bitmap, color, background } => {
                    obj.insert("rev".into(), json!(false));
                    obj.insert("i".into(), Value::Array(icon_ranges(s, bitmap, *color, *background, &mut warnings)));
                }
                RenderedFrame::Text { text, color, background, scroll, align, period_secs } => {
                    apply_text_fields(
                        &mut obj,
                        s,
                        TextRender {
                            text,
                            color: *color,
                            background: *background,
                            scroll: *scroll,
                            align: *align,
                            period_secs: *period_secs,
                        },
                        caps,
                        &mut warnings,
                        true,
                    );
                }
                RenderedFrame::BarGraph { bars, background } => {
                    obj.insert("rev".into(), json!(false));
                    obj.insert("i".into(), Value::Array(bar_graph_ranges(s, bars, *background, &mut warnings)));
                }
                RenderedFrame::HomingAxes { axes, background } => {
                    obj.insert("rev".into(), json!(false));
                    obj.insert("i".into(), Value::Array(homing_axes_ranges(s, axes, *background, &mut warnings)));
                }
                RenderedFrame::Effect(eff) => {
                    obj.insert("frz".into(), json!(false));
                    build_effect_fields(&mut obj, s, eff, caps, &mut warnings);
                }
                RenderedFrame::WledPreset { .. } => {}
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

/// Builds a `POST /json/state` payload that fades `segments` either down to `0` (`dim_to_zero`)
/// or up to each segment's configured brightness over `transition_ds` deciseconds.
pub fn build_segment_brightness_state(segments: &[BoundSegment], transition_ds: u16, dim_to_zero: bool) -> Value {
    let segs: Vec<Value> =
        segments.iter().map(|s| json!({ "id": s.seg_id, "bri": if dim_to_zero { 0 } else { s.brightness } })).collect();
    json!({
        "tt": transition_ds,
        "seg": segs,
    })
}

/// Modifies a `build_deploy_state` payload in place so new segments deploy dark (`bri: 0`,
/// `tt: 0`) before a subsequent `build_segment_brightness_state(..., false)` fade-in.
pub fn zero_segment_brightness(payload: &mut Value) {
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("tt".into(), json!(0));
        if let Some(segs) = obj.get_mut("seg").and_then(Value::as_array_mut) {
            for seg in segs {
                if let Some(seg_obj) = seg.as_object_mut()
                    && seg_obj.get("on").and_then(Value::as_bool) == Some(true)
                {
                    seg_obj.insert("bri".into(), json!(0));
                }
            }
        }
    }
}

/// Returns whether rendering `frame` on `seg` uses direct `seg[].i` pixel buffers rather than a
/// native WLED effect (`fx`), which WLED snaps instead of crossfading.
pub fn frame_uses_pixel_buffer(seg: &BoundSegment, frame: &RenderedFrame) -> bool {
    match frame {
        RenderedFrame::Bar { .. }
        | RenderedFrame::Icon { .. }
        | RenderedFrame::BarGraph { .. }
        | RenderedFrame::HomingAxes { .. } => true,
        RenderedFrame::Text { text, scroll, .. } => match scroll {
            TextScroll::Always => false,
            TextScroll::Never => true,
            TextScroll::Auto => match seg.bounds {
                SegmentBounds::Rect { x0, x1, .. } => text_pixel_width(text) <= x1.saturating_sub(x0),
                SegmentBounds::Linear { .. } => false,
            },
        },
        RenderedFrame::Effect(_) | RenderedFrame::WledPreset { .. } => false,
    }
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
    if let Some(RenderedFrame::WledPreset { preset }) = current.first() {
        if previous == current {
            return None;
        }
        let tt = segments.iter().map(|s| s.transition_ds).max().unwrap_or(5);
        return Some((json!({ "on": true, "tt": tt, "ps": preset }), warnings));
    }
    let mut tt = 0u16;
    let mut snap_transition = false;
    for ((seg, prev), cur) in segments.iter().zip(previous).zip(current) {
        if prev == cur {
            continue;
        }
        // Switching between a frozen `seg[].i` pixel buffer and a native WLED effect (`fx`)
        // must snap (`tt: 0`): WLED otherwise crossfades from the segment's underlying `Solid`
        // `col[0]` (default amber/yellow) for `tt` deciseconds before the new effect takes over.
        if frame_uses_pixel_buffer(seg, prev) != frame_uses_pixel_buffer(seg, cur) {
            snap_transition = true;
        }
        tt = tt.max(seg.transition_ds);
        let mut obj = Map::new();
        obj.insert("id".into(), json!(seg.seg_id));
        match cur {
            RenderedFrame::Bar { fill_milli, color, background, orientation } => {
                obj.insert("i".into(), Value::Array(bar_ranges(seg, *fill_milli, *color, *background, *orientation)));
            }
            RenderedFrame::Icon { bitmap, color, background } => {
                obj.insert("i".into(), Value::Array(icon_ranges(seg, bitmap, *color, *background, &mut warnings)));
            }
            RenderedFrame::Text { text, color, background, scroll, align, period_secs } => {
                apply_text_fields(
                    &mut obj,
                    seg,
                    TextRender {
                        text,
                        color: *color,
                        background: *background,
                        scroll: *scroll,
                        align: *align,
                        period_secs: *period_secs,
                    },
                    caps,
                    &mut warnings,
                    false,
                );
            }
            RenderedFrame::BarGraph { bars, background } => {
                obj.insert("i".into(), Value::Array(bar_graph_ranges(seg, bars, *background, &mut warnings)));
            }
            RenderedFrame::HomingAxes { axes, background } => {
                obj.insert("i".into(), Value::Array(homing_axes_ranges(seg, axes, *background, &mut warnings)));
            }
            RenderedFrame::Effect(eff) => {
                build_effect_fields(&mut obj, seg, eff, caps, &mut warnings);
            }
            RenderedFrame::WledPreset { .. } => {}
        }
        changed.push(Value::Object(obj));
    }
    if changed.is_empty() {
        return None;
    }
    let tt = if snap_transition { 0 } else { tt };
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
                leds: WledLedsInfo { count, maxseg: Some(16), bootps: None, matrix: None },
                ver: Some("0.15.1".into()),
                name: None,
            },
            effects: vec![
                "Solid".into(),
                "Blink".into(),
                "Breathe".into(),
                "Chase".into(),
                "Scanner".into(),
                "Scrolling Text".into(),
            ],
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
            bounds: SegmentBounds::linear(0, 7),
            brightness: 255,
            reverse: false,
            transition_ds: 5,
        };
        // 50% on 7 LEDs = 3.5 LEDs -> 3 full + 1 at 50% + 3 background.
        let ranges = bar_ranges(&seg, 500, Color::new(200, 0, 0), Color::new(0, 0, 20), None);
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
        assert_eq!(bound[1].bounds, SegmentBounds::linear(10, 20));
        assert_eq!(bind_warnings.len(), 1);
        assert!(bind_warnings[0].contains("limiting to controller's 20 LEDs"));

        let f0 = RenderedFrame::Bar {
            fill_milli: 0,
            color: Color::DEFAULT_COOL,
            background: Color::BLACK,
            orientation: None,
        };
        let f1 = RenderedFrame::Bar {
            fill_milli: 500,
            color: Color::new(128, 68, 128),
            background: Color::BLACK,
            orientation: None,
        };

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

    #[test]
    fn binds_and_renders_2d_matrix_segments() {
        let toml = r##"
[lighting.controller.panel]
host = "192.168.1.50"
matrix = [32, 8]
segments = { left = [0, 0, 8, 8], bottom_bar = [8, 7, 32, 8] }

[lighting.scene.print]
"panel.left" = { type = "progress", orientation = "vertical", color = "#00ff00", background = "#000000" }
"panel.bottom_bar" = { type = "progress", color = "#0000ff", background = "#000000" }
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let ctrl = &cfg.controllers["panel"];
        let bindings: Vec<(&Target, &AppliedAnimation)> =
            cfg.scenes["print"].bindings.iter().map(|b| (&b.target, &b.applied)).collect();
        let mut caps = test_caps(256);
        caps.info.leds.matrix = Some(WledMatrixInfo { w: 32, h: 8 });

        let (bound, bind_warnings) = bind_segments(ctrl, &bindings, &caps.info);
        assert!(bind_warnings.is_empty(), "{bind_warnings:?}");
        assert_eq!(bound[0].bounds, SegmentBounds::rect(0, 0, 8, 8));
        assert_eq!(bound[1].bounds, SegmentBounds::rect(8, 7, 32, 8));

        let f_horiz = RenderedFrame::Bar {
            fill_milli: 500,
            color: Color::new(0, 0, 255),
            background: Color::BLACK,
            orientation: None,
        };
        let f_vert = RenderedFrame::Bar {
            fill_milli: 500,
            color: Color::new(0, 255, 0),
            background: Color::BLACK,
            orientation: Some(BarOrientation::Vertical),
        };
        let (deploy, deploy_warnings) = build_deploy_state(&caps, &bound, &[f_vert, f_horiz], 0);
        assert!(deploy_warnings.is_empty(), "{deploy_warnings:?}");
        // left (8x8 vertical 50%, bottom 4 rows filled)
        assert_eq!(deploy["seg"][0]["startY"], 0);
        assert_eq!(deploy["seg"][0]["stopY"], 8);
        assert_eq!(deploy["seg"][0]["i"], json!([0, 32, [0, 0, 0], 32, 64, [0, 255, 0]]));
        // bottom_bar (24x1 horizontal 50%)
        assert_eq!(deploy["seg"][1]["start"], 8);
        assert_eq!(deploy["seg"][1]["stop"], 32);
        assert_eq!(deploy["seg"][1]["startY"], 7);
        assert_eq!(deploy["seg"][1]["stopY"], 8);
        assert_eq!(deploy["seg"][1]["i"], json!([0, 12, [0, 0, 255], 12, 24, [0, 0, 0]]));
    }

    #[test]
    fn encodes_centered_2d_icon_and_period_blink_delta() {
        let toml = r###"
[lighting.controller.panel]
host = "192.168.1.50"
matrix = [8, 8]
segments = { box = [0, 0, 4, 4] }

[lighting.scene.ok]
"panel.box" = { type = "icon", sprite = ["##", "##"], color = "#ff0000", background = "#000000", period = "1s" }
"###;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let ctrl = &cfg.controllers["panel"];
        let bindings: Vec<(&Target, &AppliedAnimation)> =
            cfg.scenes["ok"].bindings.iter().map(|b| (&b.target, &b.applied)).collect();
        let mut caps = test_caps(64);
        caps.info.leds.matrix = Some(WledMatrixInfo { w: 8, h: 8 });
        let (bound, bind_warnings) = bind_segments(ctrl, &bindings, &caps.info);
        assert!(bind_warnings.is_empty(), "{bind_warnings:?}");

        let on_frame =
            crate::animation::evaluate_applied_at(bindings[0].1, &crate::state::PrinterStatus::default(), 0.0);
        let off_frame =
            crate::animation::evaluate_applied_at(bindings[0].1, &crate::state::PrinterStatus::default(), 0.6);

        let (deploy, deploy_warnings) = build_deploy_state(&caps, &bound, std::slice::from_ref(&on_frame), 0);
        assert!(deploy_warnings.is_empty(), "{deploy_warnings:?}");
        // 2x2 centered in 4x4: row 0 off (0..4), row 1 center (5..7), row 2 center (9..11), row 3 off (12..16).
        assert_eq!(
            deploy["seg"][0]["i"],
            json!([0, 5, [0, 0, 0], 5, 7, [255, 0, 0], 7, 9, [0, 0, 0], 9, 11, [255, 0, 0], 11, 16, [0, 0, 0]])
        );

        let (delta, delta_warnings) = build_delta_state(&caps, &bound, &[on_frame], &[off_frame]).unwrap();
        assert!(delta_warnings.is_empty(), "{delta_warnings:?}");
        assert_eq!(delta["seg"][0]["i"], json!([0, 16, [0, 0, 0]]));
    }

    #[test]
    fn renders_hybrid_2d_text_and_multi_column_bar_graph() {
        let toml = r##"
[lighting.controller.panel]
host = "192.168.1.50"
matrix = [32, 8]
segments = { meters = [0, 0, 4, 4], info = [8, 0, 32, 8] }

[lighting.scene.print]
"panel.meters" = { type = "bar_graph", bars = ["heater_bed", "progress"], colors = ["#0000ff", "#ff0000"], background = "#000000" }
"panel.info" = { type = "text", text = "{progress}%", color = "#ffffff", background = "#000000" }
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let ctrl = &cfg.controllers["panel"];
        let bindings: Vec<(&Target, &AppliedAnimation)> =
            cfg.scenes["print"].bindings.iter().map(|b| (&b.target, &b.applied)).collect();
        let mut caps = test_caps(256);
        caps.info.leds.matrix = Some(WledMatrixInfo { w: 32, h: 8 });
        let (bound, bind_warnings) = bind_segments(ctrl, &bindings, &caps.info);
        assert!(bind_warnings.is_empty(), "{bind_warnings:?}");

        let mut status = crate::state::PrinterStatus { klippy_connected: true, progress: 0.5, ..Default::default() };
        status
            .readings
            .insert("heater_bed".into(), crate::state::SensorReading { temperature: 65.0, target: Some(65.0) });

        let frames: Vec<RenderedFrame> =
            bindings.iter().map(|(_, a)| crate::animation::evaluate_applied(a, &status)).collect();
        let (deploy, deploy_warnings) = build_deploy_state(&caps, &bound, &frames, 0);
        assert!(deploy_warnings.is_empty(), "{deploy_warnings:?}");
        // "panel.meters" (4x4): left 2 cols full red (heater_bed 100%), right 2 cols bottom 2 rows 50% purple.
        assert!(deploy["seg"][0].get("i").is_some());
        // "panel.info" (24x8): "50%" is 11px wide -> fits in 24px -> static pixel RLE (`i`), not Scrolling Text (`fx`).
        assert!(deploy["seg"][1].get("i").is_some());
        assert!(deploy["seg"][1].get("fx").is_none());

        // Long text (> 24px) automatically switches to WLED "Scrolling Text" (fx 5) with `"n"` set.
        let long_frame = RenderedFrame::Text {
            text: "HEATING BED 60/60".into(),
            color: Color::WHITE,
            background: Color::BLACK,
            scroll: crate::config::TextScroll::Auto,
            align: crate::config::TextAlign::Center,
            period_secs: 3.0,
        };
        let (delta, delta_warnings) =
            build_delta_state(&caps, &bound[1..2], &frames[1..2], std::slice::from_ref(&long_frame)).unwrap();
        assert!(delta_warnings.is_empty(), "{delta_warnings:?}");
        assert_eq!(delta["tt"], 0);
        assert_eq!(delta["seg"][0]["fx"], 5);
        assert_eq!(delta["seg"][0]["n"], "HEATING BED 60/60");

        // Updating an already-scrolling text preserves the segment's transition duration.
        let longer_frame = RenderedFrame::Text {
            text: "HEATING BED 65/65".into(),
            color: Color::WHITE,
            background: Color::BLACK,
            scroll: crate::config::TextScroll::Auto,
            align: crate::config::TextAlign::Center,
            period_secs: 3.0,
        };
        let (scroll_delta, scroll_warnings) =
            build_delta_state(&caps, &bound[1..2], &[long_frame], &[longer_frame]).unwrap();
        assert!(scroll_warnings.is_empty(), "{scroll_warnings:?}");
        assert_eq!(scroll_delta["tt"], 5);
    }

    #[test]
    fn builds_through_blank_fade_out_dark_deploy_and_fade_in_payloads() {
        let segs = vec![BoundSegment {
            seg_id: 0,
            animation_name: "icon".into(),
            bounds: SegmentBounds::rect(0, 0, 8, 8),
            brightness: 128,
            reverse: false,
            transition_ds: 10,
        }];
        let fade_out = build_segment_brightness_state(&segs, 5, true);
        assert_eq!(fade_out, json!({ "tt": 5, "seg": [{ "id": 0, "bri": 0 }] }));

        let caps = test_caps(64);
        let frames = vec![RenderedFrame::Effect(EffectFrame {
            effect_name: "Solid".into(),
            palette_name: None,
            colors: vec![Color::WHITE],
            speed: None,
            intensity: None,
            option_1: None,
        })];
        let (mut deploy, warnings) = build_deploy_state(&caps, &segs, &frames, 1);
        assert!(warnings.is_empty());
        zero_segment_brightness(&mut deploy);
        assert_eq!(deploy["tt"], 0);
        assert_eq!(deploy["seg"][0]["bri"], 0);

        let fade_in = build_segment_brightness_state(&segs, 5, false);
        assert_eq!(fade_in, json!({ "tt": 5, "seg": [{ "id": 0, "bri": 128 }] }));
    }

    #[test]
    fn builds_wled_preset_deploy_and_delta_payloads() {
        let caps = test_caps(256);
        let segs = vec![BoundSegment {
            seg_id: 0,
            animation_name: "idle:panel".into(),
            bounds: SegmentBounds::rect(0, 0, 32, 8),
            brightness: 255,
            reverse: false,
            transition_ds: 5,
        }];
        let frames = vec![RenderedFrame::WledPreset { preset: 6 }];
        let (deploy, warnings) = build_deploy_state(&caps, &segs, &frames, 2);
        assert!(warnings.is_empty());
        assert_eq!(deploy, json!({ "on": true, "tt": 5, "ps": 6 }));

        let prev = vec![RenderedFrame::WledPreset { preset: 5 }];
        let (delta, delta_warnings) = build_delta_state(&caps, &segs, &prev, &frames).unwrap();
        assert!(delta_warnings.is_empty());
        assert_eq!(delta, json!({ "on": true, "tt": 5, "ps": 6 }));
        assert!(build_delta_state(&caps, &segs, &frames, &frames).is_none());
    }

    #[test]
    fn renders_homing_axes_with_underline_on_24x8_segment() {
        let caps = test_caps(256);
        let segs = vec![BoundSegment {
            seg_id: 0,
            animation_name: "homing:panel.info".into(),
            bounds: SegmentBounds::rect(8, 0, 32, 8),
            brightness: 255,
            reverse: false,
            transition_ds: 0,
        }];
        let homed = Color::new(0x00, 0xff, 0x44);
        let homing = Color::new(0x00, 0xcc, 0xff);
        let unhomed = Color::new(0x22, 0x22, 0x22);
        let frames = vec![RenderedFrame::HomingAxes {
            axes: vec![('X', homed, true), ('Y', homing, false), ('Z', unhomed, false)],
            background: Color::BLACK,
        }];
        assert!(frame_uses_pixel_buffer(&segs[0], &frames[0]));
        let (deploy, warnings) = build_deploy_state(&caps, &segs, &frames, 1);
        assert!(warnings.is_empty(), "{warnings:?}");
        let runs = deploy["seg"][0]["i"].as_array().unwrap();
        assert!(!runs.is_empty());
    }
}
