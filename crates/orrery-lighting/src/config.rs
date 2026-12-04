//! Human-readable lighting configuration parsed from `orrery.toml` (via `orrery.agent.config`)
//! or from a standalone TOML file (`--config <path>`).

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};

use serde_json::{Map, Value};

/// Default cool-end temperature for a thermometer animation, in °C.
pub const DEFAULT_MIN_TEMP: f64 = 25.0;
/// Default hot-end temperature for a thermometer animation, in °C (hot enough to cause burns on
/// prolonged touch, while remaining useful during cooldown and on passive sensors).
pub const DEFAULT_MAX_TEMP: f64 = 70.0;
/// Default transition duration between lighting updates, in seconds.
pub const DEFAULT_TRANSITION_SECS: f64 = 0.5;
/// Default brightness percentage (0–100%).
pub const DEFAULT_BRIGHTNESS: u8 = 100;
/// Default unfilled background intensity percentage (0–100%) for bar animations.
pub const DEFAULT_BACKGROUND_BRIGHTNESS: u8 = 15;
/// Default speed percentage (0–100%) for animated effects.
pub const DEFAULT_SPEED: u8 = 50;

/// An RGB color with 8-bit channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Color {
    pub const BLACK: Self = Self { r: 0, g: 0, b: 0 };
    pub const WHITE: Self = Self { r: 255, g: 255, b: 255 };
    pub const DEFAULT_COOL: Self = Self { r: 0x00, g: 0x66, b: 0xff };
    pub const DEFAULT_HOT: Self = Self { r: 0xff, g: 0x22, b: 0x00 };

    #[cfg(test)]
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub const fn as_array(self) -> [u8; 3] {
        [self.r, self.g, self.b]
    }

    /// Scales a color's channels by `factor` in `[0.0, 1.0]` (used for subtle unlit backgrounds).
    pub fn dimmed(self, factor: f64) -> Self {
        let f = factor.clamp(0.0, 1.0);
        Self {
            r: (f64::from(self.r) * f).round() as u8,
            g: (f64::from(self.g) * f).round() as u8,
            b: (f64::from(self.b) * f).round() as u8,
        }
    }

    /// Parses `#RRGGBB` or `#RGB` hex colors.
    pub fn parse(text: &str) -> Result<Self, String> {
        let hex = text
            .trim()
            .strip_prefix('#')
            .ok_or_else(|| format!("expected a hex color like \"#ff2200\", got {text:?}"))?;
        match hex.len() {
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).map_err(|_| format!("invalid hex color {text:?}"))?;
                let g = u8::from_str_radix(&hex[2..4], 16).map_err(|_| format!("invalid hex color {text:?}"))?;
                let b = u8::from_str_radix(&hex[4..6], 16).map_err(|_| format!("invalid hex color {text:?}"))?;
                Ok(Self { r, g, b })
            }
            3 => {
                let nibble = |i: usize| -> Result<u8, String> {
                    let n = u8::from_str_radix(&hex[i..=i], 16).map_err(|_| format!("invalid hex color {text:?}"))?;
                    Ok(n * 17)
                };
                Ok(Self { r: nibble(0)?, g: nibble(1)?, b: nibble(2)? })
            }
            _ => Err(format!("expected \"#RRGGBB\" or \"#RGB\", got {text:?}")),
        }
    }

    /// Linearly interpolates across one or more color stops for `fraction` in `[0.0, 1.0]`.
    pub fn interpolate(stops: &[Self], fraction: f64) -> Self {
        match stops {
            [] => Self::BLACK,
            [only] => *only,
            many => {
                let t = fraction.clamp(0.0, 1.0);
                let spans = (many.len() - 1) as f64;
                let scaled = t * spans;
                let idx = (scaled.floor() as usize).min(many.len() - 2);
                let local = scaled - idx as f64;
                let a = many[idx];
                let b = many[idx + 1];
                let mix = |x: u8, y: u8| -> u8 {
                    (f64::from(x) + (f64::from(y) - f64::from(x)) * local).round().clamp(0.0, 255.0) as u8
                };
                Self { r: mix(a.r, b.r), g: mix(a.g, b.g), b: mix(a.b, b.b) }
            }
        }
    }
}

/// Which controller driver handles a configured controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Wled,
}

/// Half-open LED index range `[start, stop)` on a 1D strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentBounds {
    pub start: u16,
    pub stop: u16,
}

/// One configured lighting controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerConfig {
    pub name: String,
    pub backend: BackendKind,
    pub address: SocketAddr,
    pub segments: BTreeMap<String, SegmentBounds>,
}

impl ControllerConfig {
    /// Base HTTP URL for talking to this controller over IP.
    pub fn http_base_url(&self) -> String {
        match (self.address.ip(), self.address.port()) {
            (IpAddr::V4(ip), 80) => format!("http://{ip}"),
            (IpAddr::V4(ip), port) => format!("http://{ip}:{port}"),
            (IpAddr::V6(ip), 80) => format!("http://[{ip}]"),
            (IpAddr::V6(ip), port) => format!("http://[{ip}]:{port}"),
        }
    }
}

/// Upper bound of a thermometer animation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MaxTemp {
    /// Fixed temperature ceiling in °C.
    Fixed(f64),
    /// Follow the heater's active target temperature.
    Target,
}

/// Common visual options shared across animations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CommonVisual {
    pub brightness: u8,
    pub reverse: bool,
    pub transition_secs: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SolidConfig {
    pub color: Color,
    pub visual: CommonVisual,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BreatheConfig {
    pub colors: Vec<Color>,
    pub speed: u8,
    pub visual: CommonVisual,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BlinkConfig {
    pub color: Color,
    pub background: Color,
    pub speed: u8,
    pub duty_cycle: u8,
    pub visual: CommonVisual,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChaseConfig {
    pub color: Color,
    pub background: Color,
    pub speed: u8,
    pub width: u8,
    pub visual: CommonVisual,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScannerConfig {
    pub color: Color,
    pub background: Color,
    pub speed: u8,
    pub trail: u8,
    pub dual: bool,
    pub visual: CommonVisual,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RainbowConfig {
    pub speed: u8,
    pub size: u8,
    pub visual: CommonVisual,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThermometerConfig {
    pub heater: String,
    pub min_temp: f64,
    pub max_temp: MaxTemp,
    pub colors: Vec<Color>,
    pub background: Color,
    pub visual: CommonVisual,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProgressConfig {
    pub colors: Vec<Color>,
    pub background: Color,
    pub visual: CommonVisual,
}

/// Explicit WLED effect pass-through for advanced users who want any WLED effect by name.
#[derive(Debug, Clone, PartialEq)]
pub struct WledEffectConfig {
    pub effect: String,
    pub palette: Option<String>,
    pub colors: Vec<Color>,
    pub speed: u8,
    pub intensity: u8,
    pub visual: CommonVisual,
}

/// Supported animation types.
#[derive(Debug, Clone, PartialEq)]
pub enum AnimationKind {
    Solid(SolidConfig),
    Breathe(BreatheConfig),
    Blink(BlinkConfig),
    Chase(ChaseConfig),
    Scanner(ScannerConfig),
    Rainbow(RainbowConfig),
    Thermometer(ThermometerConfig),
    Progress(ProgressConfig),
    Wled(WledEffectConfig),
}

/// Which controller (and optional named segment) an animation drives.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Target {
    pub controller: String,
    pub segment: Option<String>,
}

impl Target {
    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("target can't be empty".into());
        }
        if let Some((controller, segment)) = trimmed.split_once('.') {
            if controller.is_empty() || segment.is_empty() || segment.contains('.') {
                return Err(format!("expected \"<controller>\" or \"<controller>.<segment>\", got {text:?}"));
            }
            Ok(Self { controller: controller.to_ascii_lowercase(), segment: Some(segment.to_ascii_lowercase()) })
        } else {
            Ok(Self { controller: trimmed.to_ascii_lowercase(), segment: None })
        }
    }
}

/// One configured animation bound to a target.
#[derive(Debug, Clone, PartialEq)]
pub struct AnimationConfig {
    pub name: String,
    pub target: Target,
    pub kind: AnimationKind,
}

impl AnimationConfig {
    pub fn visual(&self) -> CommonVisual {
        match &self.kind {
            AnimationKind::Solid(c) => c.visual,
            AnimationKind::Breathe(c) => c.visual,
            AnimationKind::Blink(c) => c.visual,
            AnimationKind::Chase(c) => c.visual,
            AnimationKind::Scanner(c) => c.visual,
            AnimationKind::Rainbow(c) => c.visual,
            AnimationKind::Thermometer(c) => c.visual,
            AnimationKind::Progress(c) => c.visual,
            AnimationKind::Wled(c) => c.visual,
        }
    }
}

/// One printer or macro state mapping to the animations that should play while active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateConfig {
    pub name: String,
    pub priority: i32,
    pub animations: Vec<String>,
}

/// Default priorities for well-known printer states when `priority` is omitted.
pub fn default_state_priority(name: &str) -> i32 {
    match name {
        "error" => 100,
        "paused" => 80,
        "heating" => 60,
        "printing" => 50,
        "complete" | "done" | "cancelled" => 40,
        "busy" => 30,
        "ready" | "idle" => 10,
        "standby" => 5,
        "disconnected" => 0,
        _ => 50,
    }
}

/// Full parsed lighting setup.
#[derive(Debug, Clone, Default)]
pub struct LightingConfig {
    pub controllers: BTreeMap<String, ControllerConfig>,
    pub animations: BTreeMap<String, AnimationConfig>,
    /// Ordered from highest priority to lowest priority.
    pub states: Vec<StateConfig>,
}

/// Parses `[lighting.controller.*]`, `[lighting.animation.*]`, and `[lighting.state.*]` maps.
pub fn parse_sections(
    controllers_map: Option<&Map<String, Value>>,
    animations_map: Option<&Map<String, Value>>,
    states_map: Option<&Map<String, Value>>,
) -> (LightingConfig, Vec<String>) {
    let mut cfg = LightingConfig::default();
    let mut warnings = Vec::new();

    if let Some(map) = controllers_map {
        for (raw_name, value) in map {
            let name = raw_name.to_ascii_lowercase();
            let Some(table) = value.as_object() else {
                warnings.push(format!("Lighting controller {name}: expected a table"));
                continue;
            };
            match parse_controller(&name, table) {
                Ok(controller) => {
                    cfg.controllers.insert(name, controller);
                }
                Err(e) => warnings.push(format!("Lighting controller {name}: {e}")),
            }
        }
    }

    if let Some(map) = animations_map {
        for (raw_name, value) in map {
            let name = raw_name.to_ascii_lowercase();
            let Some(table) = value.as_object() else {
                warnings.push(format!("Lighting animation {name}: expected a table"));
                continue;
            };
            let animation = match parse_animation(&name, table) {
                Ok(a) => a,
                Err(e) => {
                    warnings.push(format!("Lighting animation {name}: {e}"));
                    continue;
                }
            };
            let Some(controller) = cfg.controllers.get(&animation.target.controller) else {
                warnings
                    .push(format!("Lighting animation {name}: unknown controller {:?}", animation.target.controller));
                continue;
            };
            if let Some(seg) = &animation.target.segment
                && !controller.segments.contains_key(seg)
            {
                warnings.push(format!(
                    "Lighting animation {name}: controller {:?} has no segment {seg:?}",
                    controller.name
                ));
                continue;
            }
            cfg.animations.insert(name, animation);
        }
    }

    if let Some(map) = states_map {
        for (raw_name, value) in map {
            let name = raw_name.to_ascii_lowercase();
            let Some(table) = value.as_object() else {
                warnings.push(format!("Lighting state {name}: expected a table"));
                continue;
            };
            match parse_state(&name, table, &cfg.animations, &mut warnings) {
                Ok(state) => cfg.states.push(state),
                Err(e) => warnings.push(format!("Lighting state {name}: {e}")),
            }
        }
        // Highest priority first; tie-break alphabetically for determinism.
        cfg.states.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.name.cmp(&b.name)));
    } else {
        // Without [lighting.state.*], warn if multiple animations share one target (Stage 1 behavior).
        let mut seen_targets = BTreeSet::new();
        let mut dupes = Vec::new();
        for (name, anim) in &cfg.animations {
            if !seen_targets.insert(anim.target.clone()) {
                warnings.push(format!(
                    "Lighting animation {name}: target already used by another animation; ignoring (define [lighting.state.*] to switch animations by state)"
                ));
                dupes.push(name.clone());
            }
        }
        for d in dupes {
            cfg.animations.remove(&d);
        }
    }

    (cfg, warnings)
}

/// Parses a standalone TOML config file (used with `--config <path>` or `preview`).
///
/// Accepts either `[lighting.controller.*]` / `[lighting.animation.*]` / `[lighting.state.*]`
/// (the same layout as `orrery.toml`) or top-level `[controller.*]` / `[animation.*]` / `[state.*]`.
pub fn parse_toml_file(text: &str) -> Result<(LightingConfig, Vec<String>), String> {
    let root: Value = toml::from_str(text).map_err(|e| format!("invalid TOML: {e}"))?;
    let Some(table) = root.as_object() else {
        return Err("expected a TOML table at the top level".into());
    };
    let scope = match table.get("lighting") {
        Some(Value::Object(lighting)) => lighting,
        Some(_) => return Err("[lighting] must be a table".into()),
        None => table,
    };
    let get_table = |key: &str| -> Result<Option<&Map<String, Value>>, String> {
        match scope.get(key) {
            None => Ok(None),
            Some(Value::Object(m)) => Ok(Some(m)),
            Some(_) => Err(format!("[{key}] must be a table")),
        }
    };
    Ok(parse_sections(get_table("controller")?, get_table("animation")?, get_table("state")?))
}

fn parse_controller(name: &str, table: &Map<String, Value>) -> Result<ControllerConfig, String> {
    let backend = match table.get("backend") {
        None => BackendKind::Wled,
        Some(Value::String(s)) if s.eq_ignore_ascii_case("wled") => BackendKind::Wled,
        Some(Value::String(s)) => return Err(format!("unsupported backend {s:?}; expected \"wled\"")),
        Some(other) => return Err(format!("backend: expected a string, got {other}")),
    };

    let host_raw = table
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "host is required (IP address, for example \"192.168.1.50\")".to_owned())?;

    let port_override = match table.get("port") {
        None => None,
        Some(Value::Number(n)) => {
            let p = n.as_u64().and_then(|v| u16::try_from(v).ok()).filter(|&p| p > 0);
            Some(p.ok_or_else(|| format!("port: expected 1..=65535, got {n}"))?)
        }
        Some(other) => return Err(format!("port: expected a number, got {other}")),
    };

    let address = if let Ok(mut sock) = host_raw.parse::<SocketAddr>() {
        if let Some(p) = port_override {
            sock.set_port(p);
        }
        sock
    } else if let Ok(ip) = host_raw.parse::<IpAddr>() {
        SocketAddr::new(ip, port_override.unwrap_or(80))
    } else {
        return Err(format!(
            "host {host_raw:?} is not an IP address (IP addresses only, for example \"192.168.1.50\")"
        ));
    };

    let mut segments = BTreeMap::new();
    if let Some(segs_val) = table.get("segments") {
        let Some(segs_map) = segs_val.as_object() else {
            return Err(format!("segments: expected a table of {{ name = [start, stop] }}, got {segs_val}"));
        };
        for (seg_name, range_val) in segs_map {
            let key = seg_name.to_ascii_lowercase();
            let bounds = parse_segment_bounds(&key, range_val)?;
            segments.insert(key, bounds);
        }
    }

    Ok(ControllerConfig { name: name.to_owned(), backend, address, segments })
}

fn parse_segment_bounds(name: &str, value: &Value) -> Result<SegmentBounds, String> {
    let Some(arr) = value.as_array() else {
        return Err(format!("segment {name:?}: expected [start, stop], got {value}"));
    };
    if arr.len() != 2 {
        return Err(format!("segment {name:?}: expected [start, stop] with 2 integers, got {value}"));
    }
    let start = arr[0]
        .as_u64()
        .and_then(|v| u16::try_from(v).ok())
        .ok_or_else(|| format!("segment {name:?}: start must be an integer 0..=65535"))?;
    let stop = arr[1]
        .as_u64()
        .and_then(|v| u16::try_from(v).ok())
        .ok_or_else(|| format!("segment {name:?}: stop must be an integer 0..=65535"))?;
    if start >= stop {
        return Err(format!("segment {name:?}: start ({start}) must be less than stop ({stop})"));
    }
    Ok(SegmentBounds { start, stop })
}

fn parse_animation(name: &str, table: &Map<String, Value>) -> Result<AnimationConfig, String> {
    let target_raw = table
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| "target is required (for example \"case.bed\" or \"case\")".to_owned())?;
    let target = Target::parse(target_raw)?;

    let anim_type = table
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "type is required (for example \"thermometer\", \"solid\", \"breathe\")".to_owned())?;

    let visual = parse_common_visual(table)?;
    let kind = match anim_type.to_ascii_lowercase().as_str() {
        "solid" => AnimationKind::Solid(SolidConfig { color: parse_single_color(table, Color::WHITE)?, visual }),
        "breathe" => AnimationKind::Breathe(BreatheConfig {
            colors: parse_colors(table, vec![Color::WHITE])?,
            speed: parse_percent(table, "speed", DEFAULT_SPEED)?,
            visual,
        }),
        "blink" => AnimationKind::Blink(BlinkConfig {
            color: parse_single_color(table, Color::DEFAULT_HOT)?,
            background: parse_optional_color(table, "background", Color::BLACK)?,
            speed: parse_percent(table, "speed", DEFAULT_SPEED)?,
            duty_cycle: parse_percent(table, "duty_cycle", 50)?,
            visual,
        }),
        "chase" => AnimationKind::Chase(ChaseConfig {
            color: parse_single_color(table, Color::DEFAULT_COOL)?,
            background: parse_optional_color(table, "background", Color::BLACK)?,
            speed: parse_percent(table, "speed", DEFAULT_SPEED)?,
            width: parse_percent(table, "width", 30)?,
            visual,
        }),
        "scanner" => AnimationKind::Scanner(ScannerConfig {
            color: parse_single_color(table, Color::DEFAULT_COOL)?,
            background: parse_optional_color(table, "background", Color::BLACK)?,
            speed: parse_percent(table, "speed", DEFAULT_SPEED)?,
            trail: parse_percent(table, "trail", 50)?,
            dual: parse_bool(table, "dual", false)?,
            visual,
        }),
        "rainbow" => AnimationKind::Rainbow(RainbowConfig {
            speed: parse_percent(table, "speed", DEFAULT_SPEED)?,
            size: parse_percent(table, "size", 50)?,
            visual,
        }),
        "thermometer" => AnimationKind::Thermometer(parse_thermometer(table, visual)?),
        "progress" => {
            let colors = parse_colors(table, vec![Color::DEFAULT_COOL, Color::new_const(0x00, 0xcc, 0x66)])?;
            let background = parse_bar_background(table, &colors)?;
            AnimationKind::Progress(ProgressConfig { colors, background, visual })
        }
        "wled" => AnimationKind::Wled(parse_wled_effect(table, visual)?),
        other => {
            return Err(format!(
                "unsupported animation type {other:?}; expected one of: solid, breathe, blink, chase, scanner, rainbow, thermometer, progress, wled"
            ));
        }
    };

    Ok(AnimationConfig { name: name.to_owned(), target, kind })
}

impl Color {
    const fn new_const(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

fn parse_common_visual(table: &Map<String, Value>) -> Result<CommonVisual, String> {
    let brightness = parse_percent(table, "brightness", DEFAULT_BRIGHTNESS)?;
    let reverse = parse_bool(table, "reverse", false)?;
    let transition_secs = match table.get("transition") {
        None => DEFAULT_TRANSITION_SECS,
        Some(v) => {
            let secs = parse_f64("transition", v)?;
            if secs < 0.0 {
                return Err(format!("transition: expected a non-negative number of seconds, got {secs}"));
            }
            secs
        }
    };
    Ok(CommonVisual { brightness, reverse, transition_secs })
}

fn parse_thermometer(table: &Map<String, Value>, visual: CommonVisual) -> Result<ThermometerConfig, String> {
    let heater = table
        .get("heater")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "heater is required (for example \"heater_bed\" or \"extruder\")".to_owned())?
        .to_owned();

    let min_temp = match table.get("min_temp") {
        None => DEFAULT_MIN_TEMP,
        Some(v) => parse_f64("min_temp", v)?,
    };

    let max_temp = match table.get("max_temp") {
        None => MaxTemp::Fixed(DEFAULT_MAX_TEMP),
        Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("target") => MaxTemp::Target,
        Some(v) => MaxTemp::Fixed(parse_f64("max_temp", v)?),
    };

    if let MaxTemp::Fixed(max) = max_temp
        && min_temp >= max
    {
        return Err(format!("min_temp ({min_temp}) must be less than max_temp ({max})"));
    }

    let colors = parse_colors(table, vec![Color::DEFAULT_COOL, Color::DEFAULT_HOT])?;
    let background = parse_bar_background(table, &colors)?;

    Ok(ThermometerConfig { heater, min_temp, max_temp, colors, background, visual })
}

fn parse_bar_background(table: &Map<String, Value>, colors: &[Color]) -> Result<Color, String> {
    let base = match table.get("background") {
        None => colors.first().copied().unwrap_or(Color::DEFAULT_COOL),
        Some(Value::String(s)) => Color::parse(s)?,
        Some(other) => return Err(format!("background: expected a hex color string, got {other}")),
    };
    let bg_brightness = parse_percent(table, "background_brightness", DEFAULT_BACKGROUND_BRIGHTNESS)?;
    Ok(base.dimmed(f64::from(bg_brightness) / 100.0))
}

fn parse_wled_effect(table: &Map<String, Value>, visual: CommonVisual) -> Result<WledEffectConfig, String> {
    let effect = table
        .get("effect")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "effect is required for type = \"wled\" (for example \"Colorwaves\")".to_owned())?
        .to_owned();
    let palette = match table.get("palette") {
        None => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Some(other) => return Err(format!("palette: expected a non-empty string, got {other}")),
    };
    let mut colors = parse_colors(table, Vec::new())?;
    if colors.len() > 3 {
        return Err("WLED effects accept at most 3 colors".into());
    }
    if colors.is_empty() && palette.is_none() {
        colors.push(Color::WHITE);
    }
    let speed = parse_percent(table, "speed", DEFAULT_SPEED)?;
    let intensity = parse_percent(table, "intensity", 50)?;
    Ok(WledEffectConfig { effect, palette, colors, speed, intensity, visual })
}

fn parse_state(
    name: &str,
    table: &Map<String, Value>,
    known_animations: &BTreeMap<String, AnimationConfig>,
    warnings: &mut Vec<String>,
) -> Result<StateConfig, String> {
    let priority = match table.get("priority") {
        None => default_state_priority(name),
        Some(Value::Number(n)) => {
            let p = n.as_i64().and_then(|v| i32::try_from(v).ok());
            p.ok_or_else(|| format!("priority: expected an integer, got {n}"))?
        }
        Some(other) => return Err(format!("priority: expected an integer, got {other}")),
    };

    let raw_anims = match (table.get("animations"), table.get("animation")) {
        (Some(_), Some(_)) => return Err("set either animations or animation, not both".into()),
        (Some(Value::Array(items)), None) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .ok_or_else(|| format!("animations: expected animation names, got {v}"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        (Some(Value::String(s)), None) => vec![s.trim().to_ascii_lowercase()],
        (Some(other), None) => return Err(format!("animations: expected a list of animation names, got {other}")),
        (None, Some(Value::String(s))) => vec![s.trim().to_ascii_lowercase()],
        (None, Some(other)) => return Err(format!("animation: expected an animation name, got {other}")),
        (None, None) => return Err("animations is required (for example animations = [\"case_standby\"])".into()),
    };

    let mut animations = Vec::new();
    for anim_name in raw_anims {
        if known_animations.contains_key(&anim_name) {
            animations.push(anim_name);
        } else {
            warnings.push(format!("Lighting state {name}: unknown animation {anim_name:?}"));
        }
    }
    Ok(StateConfig { name: name.to_owned(), priority, animations })
}

fn parse_single_color(table: &Map<String, Value>, default: Color) -> Result<Color, String> {
    match (table.get("color"), table.get("colors")) {
        (Some(_), Some(_)) => Err("set either color or colors, not both".into()),
        (Some(Value::String(s)), None) => Color::parse(s),
        (Some(other), None) => Err(format!("color: expected a hex color string, got {other}")),
        (None, Some(Value::Array(items))) if items.len() == 1 => {
            let s = items[0].as_str().ok_or_else(|| format!("colors: expected hex strings, got {}", items[0]))?;
            Color::parse(s)
        }
        (None, Some(_)) => Err("expected a single color for this animation type".into()),
        (None, None) => Ok(default),
    }
}

fn parse_colors(table: &Map<String, Value>, default: Vec<Color>) -> Result<Vec<Color>, String> {
    match (table.get("colors"), table.get("color")) {
        (Some(_), Some(_)) => Err("set either colors or color, not both".into()),
        (Some(Value::Array(items)), None) => {
            if items.is_empty() {
                return Err("colors must contain at least one color".into());
            }
            items
                .iter()
                .map(|v| {
                    let s = v.as_str().ok_or_else(|| format!("colors: expected hex strings, got {v}"))?;
                    Color::parse(s)
                })
                .collect()
        }
        (Some(Value::String(s)), None) => Ok(vec![Color::parse(s)?]),
        (Some(other), None) => Err(format!("colors: expected a list of hex colors, got {other}")),
        (None, Some(Value::String(s))) => Ok(vec![Color::parse(s)?]),
        (None, Some(other)) => Err(format!("color: expected a hex color string, got {other}")),
        (None, None) => Ok(default),
    }
}

fn parse_optional_color(table: &Map<String, Value>, key: &str, default: Color) -> Result<Color, String> {
    match table.get(key) {
        None => Ok(default),
        Some(Value::String(s)) => Color::parse(s),
        Some(other) => Err(format!("{key}: expected a hex color string, got {other}")),
    }
}

fn parse_percent(table: &Map<String, Value>, key: &str, default: u8) -> Result<u8, String> {
    match table.get(key) {
        None => Ok(default),
        Some(Value::Number(n)) => n
            .as_u64()
            .filter(|&v| v <= 100)
            .map(|v| v as u8)
            .ok_or_else(|| format!("{key}: expected an integer 0..=100, got {n}")),
        Some(other) => Err(format!("{key}: expected an integer 0..=100, got {other}")),
    }
}

fn parse_bool(table: &Map<String, Value>, key: &str, default: bool) -> Result<bool, String> {
    match table.get(key) {
        None => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(other) => Err(format!("{key}: expected true or false, got {other}")),
    }
}

fn parse_f64(key: &str, value: &Value) -> Result<f64, String> {
    let n = value.as_f64().ok_or_else(|| format!("{key}: expected a number, got {value}"))?;
    if !n.is_finite() {
        return Err(format!("{key}: expected a finite number, got {value}"));
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_colors_and_interpolates() {
        assert_eq!(Color::parse("#0066ff").unwrap(), Color::new(0, 102, 255));
        assert_eq!(Color::parse("#f20").unwrap(), Color::new(255, 34, 0));
        assert!(Color::parse("ff2200").is_err());
        assert!(Color::parse("#12345").is_err());
        assert!(Color::parse("#zzzzzz").is_err());

        let stops = [Color::new(0, 0, 255), Color::new(255, 0, 0)];
        assert_eq!(Color::interpolate(&stops, 0.0), Color::new(0, 0, 255));
        assert_eq!(Color::interpolate(&stops, 0.5), Color::new(128, 0, 128));
        assert_eq!(Color::interpolate(&stops, 1.0), Color::new(255, 0, 0));

        let three = [Color::new(0, 0, 255), Color::new(0, 255, 0), Color::new(255, 0, 0)];
        assert_eq!(Color::interpolate(&three, 0.5), Color::new(0, 255, 0));
        assert_eq!(Color::interpolate(&three, 0.75), Color::new(128, 128, 0));
    }

    #[test]
    fn parses_valid_toml_and_normalizes_case() {
        let toml = r#"
[lighting.controller.Case]
host = "192.168.1.50"
segments = { Bed = [0, 10], Hotend = [10, 20] }

[lighting.animation.bed_temp]
target = "Case.Bed"
type = "thermometer"
heater = "heater_bed"
brightness = 50
"#;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.controllers.len(), 1);
        let ctrl = &cfg.controllers["case"];
        assert_eq!(ctrl.http_base_url(), "http://192.168.1.50");
        assert_eq!(ctrl.segments["bed"], SegmentBounds { start: 0, stop: 10 });
        assert_eq!(cfg.animations.len(), 1);
        let AnimationKind::Thermometer(t) = &cfg.animations["bed_temp"].kind else {
            panic!("expected thermometer");
        };
        assert_eq!(t.heater, "heater_bed");
        assert_eq!(t.min_temp, 25.0);
        assert_eq!(t.max_temp, MaxTemp::Fixed(70.0));
        assert_eq!(t.visual.brightness, 50);
        assert_eq!(t.background, Color::new(0, 15, 38)); // 15% of #0066ff
    }

    #[test]
    fn parses_curated_animations_wled_passthrough_and_states() {
        let toml = r##"
[lighting.controller.case]
host = "192.168.1.50"
segments = { bar = [0, 10], logo = [10, 14] }

[lighting.animation.idle_glow]
target = "case.logo"
type = "breathe"
color = "#00aaff"
speed = 35

[lighting.animation.mesh_scan]
target = "case.bar"
type = "scanner"
color = "#ff00aa"
dual = true

[lighting.animation.progress_bar]
target = "case.bar"
type = "progress"
colors = ["#0066ff", "#00cc66"]

[lighting.animation.custom_fire]
target = "case.bar"
type = "wled"
effect = "Colorwaves"
palette = "Lava"
speed = 40
intensity = 70

[lighting.state.meshing]
priority = 75
animations = ["mesh_scan"]

[lighting.state.printing]
animations = ["progress_bar", "idle_glow"]
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.animations.len(), 4);
        assert_eq!(cfg.states.len(), 2);
        assert_eq!(cfg.states[0].name, "meshing");
        assert_eq!(cfg.states[0].priority, 75);
        assert_eq!(cfg.states[1].name, "printing");
        assert_eq!(cfg.states[1].priority, 50);
    }

    #[test]
    fn parses_top_level_standalone_toml() {
        let toml = r##"
[controller.strip]
host = "127.0.0.1:8080"

[animation.hotend]
target = "strip"
type = "thermometer"
heater = "extruder"
max_temp = "target"
color = "#ff8800"
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.controllers["strip"].http_base_url(), "http://127.0.0.1:8080");
        let AnimationKind::Thermometer(t) = &cfg.animations["hotend"].kind else {
            panic!("expected thermometer");
        };
        assert_eq!(t.max_temp, MaxTemp::Target);
        assert_eq!(t.colors, vec![Color::new(0xff, 0x88, 0x00)]);
    }

    #[test]
    fn warns_on_bad_entries_without_failing_valid_ones() {
        let toml = r#"
[lighting.controller.bad_host]
host = "wled-case.local"

[lighting.controller.good]
host = "192.168.1.50"
segments = { bed = [0, 10] }

[lighting.animation.bad_target]
target = "good.missing"
type = "thermometer"
heater = "heater_bed"

[lighting.animation.bad_range]
target = "good.bed"
type = "thermometer"
heater = "heater_bed"
min_temp = 80.0
max_temp = 70.0

[lighting.animation.ok]
target = "good.bed"
type = "thermometer"
heater = "heater_bed"
"#;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert_eq!(cfg.controllers.len(), 1);
        assert_eq!(cfg.animations.len(), 1);
        assert!(cfg.animations.contains_key("ok"));
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("not an IP address")));
        assert!(warnings.iter().any(|w| w.contains("no segment \"missing\"")));
        assert!(warnings.iter().any(|w| w.contains("min_temp")));
    }
}
