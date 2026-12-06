//! Human-readable lighting configuration parsed from `orrery.toml` (via `orrery.agent.config`)
//! or from a standalone TOML file (`--config <path>`).
//!
//! - `[lighting.controller.<name>]` defines controllers and named 1D LED segments.
//! - `[lighting.animation.<name>]` defines reusable, target-free animations.
//! - `[lighting.scene.<name>]` applies animations sparsely to targets, with optional scene-wide or
//!   per-target `brightness` and `transition` overrides, explicit printer-state triggers (`on`),
//!   and auto-transition timers (`duration` + `next`).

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
/// Minimum total transition duration (in seconds) when `through_blank = true` splits the fade
/// into a fade-out to black followed by a fade-in to the new scene.
pub const MIN_THROUGH_BLANK_TRANSITION_SECS: f64 = 0.5;
/// Default brightness percentage (0–100%).
pub const DEFAULT_BRIGHTNESS: u8 = 100;
/// Default unfilled background intensity percentage (0–100%) for bar animations.
pub const DEFAULT_BACKGROUND_BRIGHTNESS: u8 = 15;
/// Default animation cycle period in seconds (`breathe`, `blink`, `chase`, `scanner`, `rainbow`).
pub const DEFAULT_PERIOD_SECS: f64 = 2.0;
/// Default speed percentage (0–100%) for raw `type = "wled"` effects.
pub const DEFAULT_SPEED: u8 = 50;

/// Automatic printer-state trigger for a `[lighting.scene.*]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trigger {
    Error,
    Paused,
    Homing,
    /// Fires when any of the named Klipper heaters is actively heating (`target > 0` and
    /// `temperature < target - 2.0`).
    Heating(Vec<String>),
    DisplayActivity,
    Printing,
    Complete,
    Cancelled,
    Busy,
    Ready,
    Standby,
    Disconnected,
}

impl Trigger {
    pub fn default_priority(&self) -> i32 {
        match self {
            Self::Error => 100,
            Self::Paused => 80,
            Self::Homing => 70,
            Self::Heating(_) => 60,
            Self::DisplayActivity => 55,
            Self::Printing => 50,
            Self::Complete | Self::Cancelled => 40,
            Self::Busy => 30,
            Self::Ready => 10,
            Self::Standby => 5,
            Self::Disconnected => 0,
        }
    }
}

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

    const fn new_const(r: u8, g: u8, b: u8) -> Self {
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

/// 2D matrix dimensions (`[width, height]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatrixSize {
    pub width: u16,
    pub height: u16,
}

/// Which controller driver handles a configured controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendKind {
    Wled { endpoint: ControllerEndpoint, preset: Option<ControllerPreset>, matrix: Option<MatrixSize> },
    Klipper { device: String },
}

/// Half-open LED coordinate bounds: 1D `[start, stop)` or 2D `[x0, y0, x1, y1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentBounds {
    Linear { start: u16, stop: u16 },
    Rect { x0: u16, y0: u16, x1: u16, y1: u16 },
}

impl SegmentBounds {
    pub fn linear(start: u16, stop: u16) -> Self {
        Self::Linear { start, stop }
    }

    pub fn rect(x0: u16, y0: u16, x1: u16, y1: u16) -> Self {
        Self::Rect { x0, y0, x1, y1 }
    }

    pub fn intersects(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::Linear { start: a0, stop: a1 }, Self::Linear { start: b0, stop: b1 }) => a0 < b1 && b0 < a1,
            (Self::Rect { x0: ax0, y0: ay0, x1: ax1, y1: ay1 }, Self::Rect { x0: bx0, y0: by0, x1: bx1, y1: by1 }) => {
                ax0 < bx1 && bx0 < ax1 && ay0 < by1 && by0 < ay1
            }
            _ => false,
        }
    }
}

/// Fill direction for 2D `thermometer` and `progress` bars.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarOrientation {
    Horizontal,
    Vertical,
}

/// How to reach a configured controller over IP, `.local` mDNS, or DNS hostname.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControllerEndpoint {
    Ip(SocketAddr),
    Hostname { host: String, port: u16 },
}

/// Opt-in WLED flash preset persistence for a controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerPreset {
    pub slot: u8,
    pub scene: String,
    pub autoboot: bool,
}

/// One configured lighting controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerConfig {
    pub name: String,
    pub backend: BackendKind,
    pub segments: BTreeMap<String, SegmentBounds>,
}

/// Formats `http://<ip>[:<port>]` (omitting `:80` and bracketing IPv6).
pub fn format_http_base_url(ip: IpAddr, port: u16) -> String {
    match (ip, port) {
        (IpAddr::V4(ip), 80) => format!("http://{ip}"),
        (IpAddr::V4(ip), port) => format!("http://{ip}:{port}"),
        (IpAddr::V6(ip), 80) => format!("http://[{ip}]"),
        (IpAddr::V6(ip), port) => format!("http://[{ip}]:{port}"),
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

#[derive(Debug, Clone, PartialEq)]
pub struct SolidConfig {
    pub color: Color,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BreatheConfig {
    pub colors: Vec<Color>,
    pub period_secs: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BlinkConfig {
    pub color: Color,
    pub background: Color,
    pub period_secs: f64,
    pub duty_cycle: u8,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChaseConfig {
    pub color: Color,
    pub background: Color,
    pub period_secs: f64,
    pub width: u8,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScannerConfig {
    pub color: Color,
    pub background: Color,
    pub period_secs: f64,
    pub trail: u8,
    pub dual: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RainbowConfig {
    pub period_secs: f64,
    pub size: u8,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThermometerConfig {
    pub heater: String,
    pub min_temp: f64,
    pub max_temp: MaxTemp,
    pub colors: Vec<Color>,
    pub background: Color,
    pub orientation: Option<BarOrientation>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProgressConfig {
    pub colors: Vec<Color>,
    pub background: Color,
    pub orientation: Option<BarOrientation>,
}

/// Explicit WLED effect pass-through for advanced users who want any WLED effect by name.
#[derive(Debug, Clone, PartialEq)]
pub struct WledEffectConfig {
    pub effect: String,
    pub palette: Option<String>,
    pub colors: Vec<Color>,
    pub speed: u8,
    pub intensity: u8,
}

/// A 2D monochrome pixel bitmap (`width * height` row-major booleans; `true` = foreground).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IconBitmap {
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<bool>,
}

/// 2D icon / sprite animation displayed centered in a rectangular matrix segment.
#[derive(Debug, Clone, PartialEq)]
pub struct IconConfig {
    pub bitmap: IconBitmap,
    pub color: Color,
    pub background: Color,
    pub period_secs: Option<f64>,
}

/// Scroll mode for 2D `text` animations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextScroll {
    /// Scroll via WLED `"Scrolling Text"` when wider than the segment; static `seg[].i` otherwise.
    Auto,
    /// Always scroll via WLED `"Scrolling Text"`.
    Always,
    /// Always render static pixels via `seg[].i`.
    Never,
}

/// Horizontal alignment for static 2D `text` rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}

/// 2D text / template animation rendered on a rectangular matrix segment.
#[derive(Debug, Clone, PartialEq)]
pub struct TextConfig {
    pub text: String,
    pub color: Color,
    pub background: Color,
    pub scroll: TextScroll,
    pub align: TextAlign,
    pub period_secs: f64,
}

/// One column data source in a 2D `bar_graph` animation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BarGraphSource {
    Progress,
    Heater(String),
}

/// Multi-column 2D bar graph animation.
#[derive(Debug, Clone, PartialEq)]
pub struct BarGraphConfig {
    pub bars: Vec<BarGraphSource>,
    pub colors: Vec<Color>,
    pub background: Color,
}

/// 2D `X Y Z` homing-progress and axis-lock animation.
#[derive(Debug, Clone, PartialEq)]
pub struct HomingAxesConfig {
    pub axes: String,
    pub unhomed_color: Color,
    pub homing_color: Color,
    pub homed_color: Color,
    pub background: Color,
    pub period_secs: f64,
    pub underline: bool,
}

/// Explicit WLED preset activation (`POST /json/state` `{"ps": <slot>}`) for a whole controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WledPresetConfig {
    pub preset: u8,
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
    Icon(IconConfig),
    Text(TextConfig),
    BarGraph(BarGraphConfig),
    HomingAxes(HomingAxesConfig),
    Wled(WledEffectConfig),
    WledPreset(WledPresetConfig),
}

/// Reusable, target-free animation definition.
#[derive(Debug, Clone, PartialEq)]
pub struct AnimationDef {
    pub name: String,
    pub kind: AnimationKind,
    pub brightness: Option<u8>,
    pub reverse: Option<bool>,
    pub transition_secs: Option<f64>,
}

/// Resolved animation applied to a concrete target when a scene is entered.
#[derive(Debug, Clone, PartialEq)]
pub struct AppliedAnimation {
    pub label: String,
    pub kind: AnimationKind,
    pub brightness: u8,
    pub reverse: bool,
    pub transition_secs: f64,
    pub through_blank: Option<bool>,
}

/// Which controller (and optional named segment) a scene binding targets.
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

/// One target binding inside a `[lighting.scene.*]` table.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneBinding {
    pub target: Target,
    pub applied: AppliedAnimation,
}

/// One configured lighting scene.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneConfig {
    pub name: String,
    /// Explicit automatic printer-state triggers (`on = "heating"`, `heater = "heater_bed"`, etc.).
    pub on: Vec<Trigger>,
    /// Priority used to break ties when multiple automatic triggers are active simultaneously.
    pub priority: i32,
    /// Optional auto-transition timer duration in seconds.
    pub duration_secs: Option<f64>,
    /// Scene to apply when `duration_secs` expires (if `None`, re-evaluates automatic state).
    pub next: Option<String>,
    /// Whether entering another scene cancels a pending timer started by this scene.
    pub cancel_on_change: bool,
    pub brightness: Option<u8>,
    pub transition_secs: Option<f64>,
    pub through_blank: Option<bool>,
    pub bindings: Vec<SceneBinding>,
}

/// Full parsed lighting setup.
#[derive(Debug, Clone, Default)]
pub struct LightingConfig {
    pub controllers: BTreeMap<String, ControllerConfig>,
    pub animations: BTreeMap<String, AnimationDef>,
    pub scenes: BTreeMap<String, SceneConfig>,
}

/// Parses `[lighting.controller.*]`, `[lighting.animation.*]`, and `[lighting.scene.*]` maps.
pub fn parse_sections(
    controllers_map: Option<&Map<String, Value>>,
    animations_map: Option<&Map<String, Value>>,
    scenes_map: Option<&Map<String, Value>>,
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
            match parse_animation_def(&name, table) {
                Ok(anim) => {
                    cfg.animations.insert(name, anim);
                }
                Err(e) => warnings.push(format!("Lighting animation {name}: {e}")),
            }
        }
    }

    if let Some(map) = scenes_map {
        for (raw_name, value) in map {
            let name = raw_name.to_ascii_lowercase();
            let Some(table) = value.as_object() else {
                warnings.push(format!("Lighting scene {name}: expected a table"));
                continue;
            };
            match parse_scene(&name, table, &cfg.controllers, &cfg.animations) {
                Ok(scene) => {
                    cfg.scenes.insert(name, scene);
                }
                Err(e) => warnings.push(format!("Lighting scene {name}: {e}")),
            }
        }
        // Validate `next` targets and controller `preset_scene` references after all scenes are loaded.
        let scene_names: BTreeSet<String> = cfg.scenes.keys().cloned().collect();
        for scene in cfg.scenes.values_mut() {
            if let Some(next_name) = &scene.next
                && !scene_names.contains(next_name)
            {
                warnings.push(format!(
                    "Lighting scene {}: next scene {next_name:?} does not exist; ignoring next",
                    scene.name
                ));
                scene.next = None;
            }
        }
    }

    for controller in cfg.controllers.values_mut() {
        let BackendKind::Wled { preset, .. } = &mut controller.backend else { continue };
        let Some(p) = preset else { continue };
        match cfg.scenes.get(&p.scene) {
            None => {
                warnings.push(format!(
                    "Lighting controller {}: preset_scene {:?} does not exist; ignoring preset_slot",
                    controller.name, p.scene
                ));
                *preset = None;
            }
            Some(scene) if !scene.bindings.iter().any(|b| b.target.controller == controller.name) => {
                warnings.push(format!(
                    "Lighting controller {}: preset_scene {:?} does not target this controller; ignoring preset_slot",
                    controller.name, p.scene
                ));
                *preset = None;
            }
            Some(_) => {}
        }
    }

    (cfg, warnings)
}

/// Parses a standalone TOML config file (used with `--config <path>` or `preview`).
///
/// Accepts either `[lighting.controller.*]` / `[lighting.animation.*]` / `[lighting.scene.*]`
/// (the same layout as `orrery.toml`) or top-level `[controller.*]` / `[animation.*]` / `[scene.*]`.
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
    Ok(parse_sections(get_table("controller")?, get_table("animation")?, get_table("scene")?))
}

fn parse_controller(name: &str, table: &Map<String, Value>) -> Result<ControllerConfig, String> {
    let backend_type = match table.get("backend") {
        None => "wled",
        Some(Value::String(s)) if s.eq_ignore_ascii_case("wled") => "wled",
        Some(Value::String(s)) if s.eq_ignore_ascii_case("klipper") => "klipper",
        Some(Value::String(s)) => return Err(format!("unsupported backend {s:?}; expected \"wled\" or \"klipper\"")),
        Some(other) => return Err(format!("backend: expected a string, got {other}")),
    };

    let matrix = match table.get("matrix") {
        None => None,
        Some(v) => Some(parse_matrix_size(v)?),
    };

    let mut segments = BTreeMap::new();
    if let Some(segs_val) = table.get("segments") {
        let Some(segs_map) = segs_val.as_object() else {
            return Err(format!("segments: expected a table, got {segs_val}"));
        };
        for (seg_name, range_val) in segs_map {
            let key = seg_name.to_ascii_lowercase();
            let bounds = if let Some(m) = matrix {
                parse_rect_bounds(&key, range_val, m)?
            } else {
                parse_segment_bounds(&key, range_val)?
            };
            segments.insert(key, bounds);
        }
    }

    let backend = if backend_type == "klipper" {
        for forbidden in ["host", "port", "matrix", "preset_slot", "preset_scene", "preset_autoboot"] {
            if table.contains_key(forbidden) {
                return Err(format!("{forbidden} is only valid for backend = \"wled\""));
            }
        }
        let device = table
            .get("device")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "device is required for backend = \"klipper\" (for example \"neopixel LCD\")".to_owned())?
            .to_owned();
        BackendKind::Klipper { device }
    } else {
        if table.contains_key("device") {
            return Err("device is only valid for backend = \"klipper\"".into());
        }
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

        let endpoint = parse_controller_endpoint(host_raw, port_override)?;

        let preset_slot = parse_optional_preset_id(table, "preset_slot")?;
        let preset_scene = match table.get("preset_scene") {
            None => None,
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_ascii_lowercase()),
            Some(other) => return Err(format!("preset_scene: expected a scene name, got {other}")),
        };
        let preset_autoboot_opt = parse_optional_bool(table, "preset_autoboot")?;
        let preset = match (preset_slot, preset_scene, preset_autoboot_opt) {
            (Some(slot), Some(scene), autoboot) => {
                Some(ControllerPreset { slot, scene, autoboot: autoboot.unwrap_or(true) })
            }
            (Some(_), None, _) => return Err("preset_slot requires preset_scene".into()),
            (None, Some(_), _) => return Err("preset_scene requires preset_slot".into()),
            (None, None, Some(_)) => return Err("preset_autoboot requires preset_slot".into()),
            (None, None, None) => None,
        };
        BackendKind::Wled { endpoint, preset, matrix }
    };

    Ok(ControllerConfig { name: name.to_owned(), backend, segments })
}

fn parse_controller_endpoint(host_raw: &str, port_override: Option<u16>) -> Result<ControllerEndpoint, String> {
    if let Ok(mut sock) = host_raw.parse::<SocketAddr>() {
        if let Some(p) = port_override {
            sock.set_port(p);
        }
        return Ok(ControllerEndpoint::Ip(sock));
    }
    if let Ok(ip) = host_raw.parse::<IpAddr>() {
        return Ok(ControllerEndpoint::Ip(SocketAddr::new(ip, port_override.unwrap_or(80))));
    }
    let (host, embedded_port) = match host_raw.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => {
            let port = p
                .parse::<u16>()
                .ok()
                .filter(|&v| v > 0)
                .ok_or_else(|| format!("host {host_raw:?} has invalid port {p:?}"))?;
            (h, Some(port))
        }
        _ => (host_raw, None),
    };
    let trimmed = host.trim_end_matches('.');
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.chars().any(char::is_whitespace) {
        return Err(format!(
            "host {host_raw:?} must be an IP address or hostname (for example \"192.168.1.50\" or \"wled-case.local\")"
        ));
    }
    Ok(ControllerEndpoint::Hostname { host: trimmed.to_owned(), port: port_override.or(embedded_port).unwrap_or(80) })
}

fn parse_matrix_size(value: &Value) -> Result<MatrixSize, String> {
    let Some(arr) = value.as_array() else {
        return Err(format!("matrix: expected [width, height], got {value}"));
    };
    if arr.len() != 2 {
        return Err(format!("matrix: expected [width, height] with 2 integers, got {value}"));
    }
    let width = arr[0]
        .as_u64()
        .and_then(|v| u16::try_from(v).ok())
        .filter(|&v| v > 0)
        .ok_or_else(|| "matrix: width must be an integer 1..=65535".to_owned())?;
    let height = arr[1]
        .as_u64()
        .and_then(|v| u16::try_from(v).ok())
        .filter(|&v| v > 0)
        .ok_or_else(|| "matrix: height must be an integer 1..=65535".to_owned())?;
    Ok(MatrixSize { width, height })
}

fn parse_rect_bounds(name: &str, value: &Value, matrix: MatrixSize) -> Result<SegmentBounds, String> {
    let Some(arr) = value.as_array() else {
        return Err(format!("segment {name:?}: expected [x0, y0, x1, y1], got {value}"));
    };
    if arr.len() != 4 {
        return Err(format!("segment {name:?}: expected [x0, y0, x1, y1] with 4 integers, got {value}"));
    }
    let coord = |idx: usize, label: &str| -> Result<u16, String> {
        arr[idx]
            .as_u64()
            .and_then(|v| u16::try_from(v).ok())
            .ok_or_else(|| format!("segment {name:?}: {label} must be an integer 0..=65535"))
    };
    let (x0, y0, x1, y1) = (coord(0, "x0")?, coord(1, "y0")?, coord(2, "x1")?, coord(3, "y1")?);
    if x0 >= x1 || y0 >= y1 {
        return Err(format!("segment {name:?}: expected x0 < x1 and y0 < y1, got [{x0}, {y0}, {x1}, {y1}]"));
    }
    if x1 > matrix.width || y1 > matrix.height {
        return Err(format!(
            "segment {name:?}: [{x0}, {y0}, {x1}, {y1}] exceeds matrix {}x{}",
            matrix.width, matrix.height
        ));
    }
    Ok(SegmentBounds::rect(x0, y0, x1, y1))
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
    Ok(SegmentBounds::linear(start, stop))
}

fn parse_animation_def(name: &str, table: &Map<String, Value>) -> Result<AnimationDef, String> {
    let anim_type = table
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "type is required (for example \"thermometer\", \"solid\", \"breathe\")".to_owned())?;

    let kind = match anim_type.to_ascii_lowercase().as_str() {
        "solid" => AnimationKind::Solid(SolidConfig { color: parse_single_color(table, Color::WHITE)? }),
        "breathe" => AnimationKind::Breathe(BreatheConfig {
            colors: parse_colors(table, vec![Color::WHITE])?,
            period_secs: parse_period(table)?,
        }),
        "blink" => AnimationKind::Blink(BlinkConfig {
            color: parse_single_color(table, Color::DEFAULT_HOT)?,
            background: parse_background(table, Color::BLACK)?,
            period_secs: parse_period(table)?,
            duty_cycle: parse_percent(table, "duty_cycle", 50)?,
        }),
        "chase" => AnimationKind::Chase(ChaseConfig {
            color: parse_single_color(table, Color::DEFAULT_COOL)?,
            background: parse_background(table, Color::BLACK)?,
            period_secs: parse_period(table)?,
            width: parse_percent(table, "width", 30)?,
        }),
        "scanner" => AnimationKind::Scanner(ScannerConfig {
            color: parse_single_color(table, Color::DEFAULT_COOL)?,
            background: parse_background(table, Color::BLACK)?,
            period_secs: parse_period(table)?,
            trail: parse_percent(table, "trail", 50)?,
            dual: parse_bool(table, "dual", false)?,
        }),
        "rainbow" => AnimationKind::Rainbow(RainbowConfig {
            period_secs: parse_period(table)?,
            size: parse_percent(table, "size", 50)?,
        }),
        "thermometer" => AnimationKind::Thermometer(parse_thermometer(table)?),
        "progress" => {
            let colors = parse_colors(table, vec![Color::DEFAULT_COOL, Color::new_const(0x00, 0xcc, 0x66)])?;
            let background = parse_background(table, colors.first().copied().unwrap_or(Color::DEFAULT_COOL))?;
            let orientation = parse_optional_orientation(table)?;
            AnimationKind::Progress(ProgressConfig { colors, background, orientation })
        }
        "icon" => AnimationKind::Icon(parse_icon(table)?),
        "text" => AnimationKind::Text(parse_text(table)?),
        "bar_graph" => AnimationKind::BarGraph(parse_bar_graph(table)?),
        "homing_axes" => AnimationKind::HomingAxes(parse_homing_axes(table)?),
        "wled" => AnimationKind::Wled(parse_wled_effect(table)?),
        "wled_preset" => {
            let preset = parse_optional_preset_id(table, "preset")?
                .ok_or_else(|| "wled_preset: preset slot (1..=250) is required".to_owned())?;
            AnimationKind::WledPreset(WledPresetConfig { preset })
        }
        other => {
            return Err(format!(
                "unsupported animation type {other:?}; expected one of: solid, breathe, blink, chase, scanner, rainbow, thermometer, progress, icon, text, bar_graph, homing_axes, wled, wled_preset"
            ));
        }
    };

    let brightness = parse_optional_percent(table, "brightness")?;
    let reverse = parse_optional_bool(table, "reverse")?;
    let transition_secs = parse_optional_nonneg_f64(table, "transition")?;

    Ok(AnimationDef { name: name.to_owned(), kind, brightness, reverse, transition_secs })
}

fn parse_scene(
    name: &str,
    table: &Map<String, Value>,
    controllers: &BTreeMap<String, ControllerConfig>,
    animations: &BTreeMap<String, AnimationDef>,
) -> Result<SceneConfig, String> {
    let on = parse_triggers(table)?;
    let default_prio = on.iter().map(Trigger::default_priority).max().unwrap_or(50);
    let priority = match table.get("priority") {
        None => default_prio,
        Some(Value::Number(n)) => n
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| format!("priority: expected an integer, got {n}"))?,
        Some(other) => return Err(format!("priority: expected an integer, got {other}")),
    };
    let duration_secs = match parse_optional_nonneg_f64(table, "duration")? {
        Some(d) if d <= 0.0 => return Err("duration must be greater than 0 seconds".into()),
        other => other,
    };
    let next = match table.get("next") {
        None => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_ascii_lowercase()),
        Some(other) => return Err(format!("next: expected a scene name, got {other}")),
    };
    let cancel_on_change = parse_bool(table, "cancel_on_change", true)?;
    let scene_brightness = parse_optional_percent(table, "brightness")?;
    let scene_transition = parse_optional_nonneg_f64(table, "transition")?;
    let through_blank = parse_through_blank(table)?;

    let mut raw_bindings: Vec<(Target, AppliedAnimation)> = Vec::new();
    let mut whole_controllers = BTreeSet::new();
    let mut segmented_controllers = BTreeSet::new();

    for (key, value) in table {
        if matches!(
            key.as_str(),
            "on" | "priority"
                | "duration"
                | "next"
                | "cancel_on_change"
                | "brightness"
                | "transition"
                | "through_blank"
        ) {
            continue;
        }
        let target = Target::parse(key)?;
        let Some(ctrl) = controllers.get(&target.controller) else {
            return Err(format!("unknown controller {:?}", target.controller));
        };
        if let Some(seg) = &target.segment {
            if !ctrl.segments.contains_key(seg) {
                return Err(format!("controller {:?} has no segment {seg:?}", ctrl.name));
            }
            segmented_controllers.insert(target.controller.clone());
        } else {
            whole_controllers.insert(target.controller.clone());
        }
        let applied =
            parse_scene_target_value(name, key, value, animations, scene_brightness, scene_transition, through_blank)?;
        if matches!(applied.kind, AnimationKind::WledPreset(_)) {
            if target.segment.is_some() {
                return Err(format!(
                    "target {key:?}: wled_preset must target the whole controller (for example {:?}), not a segment",
                    target.controller
                ));
            }
            if !matches!(ctrl.backend, BackendKind::Wled { .. }) {
                return Err(format!("target {key:?}: wled_preset is only supported on WLED controllers"));
            }
        }
        raw_bindings.push((target, applied));
    }

    if let Some(conflict) = whole_controllers.intersection(&segmented_controllers).next() {
        return Err(format!(
            "targets both controller {conflict:?} and a segment on {conflict:?}; pick one or the other"
        ));
    }

    // Reject overlapping segments within the same scene.
    for i in 0..raw_bindings.len() {
        let (t1, _) = &raw_bindings[i];
        let Some(s1) = &t1.segment else { continue };
        let b1 = controllers[&t1.controller].segments[s1];
        for (t2, _) in &raw_bindings[i + 1..] {
            if t1.controller == t2.controller
                && let Some(s2) = &t2.segment
                && b1.intersects(&controllers[&t2.controller].segments[s2])
            {
                return Err(format!(
                    "targets overlapping segments {s1:?} and {s2:?} on controller {:?}",
                    t1.controller
                ));
            }
        }
    }

    // Expand whole-controller targets into defined segments when non-overlapping so WLED never
    // receives overlapping segments when another scene later updates a single segment.
    let mut bindings = Vec::new();
    for (target, applied) in raw_bindings {
        if target.segment.is_none() && !matches!(applied.kind, AnimationKind::WledPreset(_)) {
            let ctrl = &controllers[&target.controller];
            let segs: Vec<(&String, &SegmentBounds)> = ctrl.segments.iter().collect();
            let has_overlap = (0..segs.len()).any(|i| (i + 1..segs.len()).any(|j| segs[i].1.intersects(segs[j].1)));
            if !ctrl.segments.is_empty() && !has_overlap {
                for seg_name in ctrl.segments.keys() {
                    bindings.push(SceneBinding {
                        target: Target { controller: target.controller.clone(), segment: Some(seg_name.clone()) },
                        applied: applied.clone(),
                    });
                }
                continue;
            }
        }
        bindings.push(SceneBinding { target, applied });
    }

    Ok(SceneConfig {
        name: name.to_owned(),
        on,
        priority,
        duration_secs,
        next,
        cancel_on_change,
        brightness: scene_brightness,
        transition_secs: scene_transition,
        through_blank,
        bindings,
    })
}

fn parse_scene_target_value(
    scene_name: &str,
    target_key: &str,
    value: &Value,
    animations: &BTreeMap<String, AnimationDef>,
    scene_brightness: Option<u8>,
    scene_transition: Option<f64>,
    through_blank: Option<bool>,
) -> Result<AppliedAnimation, String> {
    match value {
        Value::String(anim_name) => {
            let key = anim_name.trim().to_ascii_lowercase();
            let def = animations
                .get(&key)
                .ok_or_else(|| format!("target {target_key:?}: unknown animation {anim_name:?}"))?;
            Ok(resolve_applied(def, None, None, None, scene_brightness, scene_transition, through_blank))
        }
        Value::Object(obj) => {
            if let Some(anim_val) = obj.get("animation") {
                if obj.contains_key("type") {
                    return Err(format!("target {target_key:?}: set either animation or type, not both"));
                }
                let anim_name =
                    anim_val.as_str().ok_or_else(|| format!("target {target_key:?}: animation must be a string"))?;
                let key = anim_name.trim().to_ascii_lowercase();
                let def = animations
                    .get(&key)
                    .ok_or_else(|| format!("target {target_key:?}: unknown animation {anim_name:?}"))?;
                let ov_bri = parse_optional_percent(obj, "brightness")?;
                let ov_rev = parse_optional_bool(obj, "reverse")?;
                let ov_trans = parse_optional_nonneg_f64(obj, "transition")?;
                Ok(resolve_applied(def, ov_bri, ov_rev, ov_trans, scene_brightness, scene_transition, through_blank))
            } else {
                let inline_label = format!("{scene_name}:{target_key}");
                let def = parse_animation_def(&inline_label, obj)?;
                Ok(resolve_applied(
                    &def,
                    def.brightness,
                    def.reverse,
                    def.transition_secs,
                    scene_brightness,
                    scene_transition,
                    through_blank,
                ))
            }
        }
        other => Err(format!("target {target_key:?}: expected an animation name or table, got {other}")),
    }
}

fn resolve_applied(
    def: &AnimationDef,
    override_brightness: Option<u8>,
    override_reverse: Option<bool>,
    override_transition: Option<f64>,
    scene_brightness: Option<u8>,
    scene_transition: Option<f64>,
    through_blank: Option<bool>,
) -> AppliedAnimation {
    let raw_transition =
        override_transition.or(scene_transition).or(def.transition_secs).unwrap_or(DEFAULT_TRANSITION_SECS);
    let transition_secs = match through_blank {
        Some(true) => raw_transition.max(MIN_THROUGH_BLANK_TRANSITION_SECS),
        _ => raw_transition,
    };
    AppliedAnimation {
        label: def.name.clone(),
        kind: def.kind.clone(),
        brightness: override_brightness.or(scene_brightness).or(def.brightness).unwrap_or(DEFAULT_BRIGHTNESS),
        reverse: override_reverse.or(def.reverse).unwrap_or(false),
        transition_secs,
        through_blank,
    }
}

fn parse_optional_preset_id(table: &Map<String, Value>, key: &str) -> Result<Option<u8>, String> {
    match table.get(key) {
        None => Ok(None),
        Some(Value::Number(n)) => {
            let slot = n.as_u64().and_then(|v| u8::try_from(v).ok()).filter(|&v| (1..=250).contains(&v));
            Ok(Some(slot.ok_or_else(|| format!("{key}: expected an integer 1..=250, got {n}"))?))
        }
        Some(other) => Err(format!("{key}: expected an integer 1..=250, got {other}")),
    }
}

fn parse_through_blank(table: &Map<String, Value>) -> Result<Option<bool>, String> {
    match table.get("through_blank") {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(None),
            "true" => Ok(Some(true)),
            "false" => Ok(Some(false)),
            other => Err(format!("through_blank: invalid value {other:?}; expected \"auto\", true, or false")),
        },
        Some(other) => Err(format!("through_blank: expected \"auto\" or a boolean, got {other}")),
    }
}

fn parse_triggers(table: &Map<String, Value>) -> Result<Vec<Trigger>, String> {
    let raw: Vec<String> = match table.get("on") {
        None => return Ok(Vec::new()),
        Some(Value::String(s)) => vec![s.trim().to_owned()],
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str().map(|s| s.trim().to_owned()).ok_or_else(|| format!("on: expected trigger names, got {v}"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(other) => return Err(format!("on: expected a trigger name or list, got {other}")),
    };

    raw.into_iter().map(|entry| parse_trigger_entry(&entry)).collect()
}

fn parse_trigger_entry(entry: &str) -> Result<Trigger, String> {
    let (name, args) = if entry.contains('[') || entry.contains(']') {
        let (raw_name, raw_args) = entry
            .strip_suffix(']')
            .and_then(|s| s.split_once('['))
            .ok_or_else(|| format!("on: malformed trigger {entry:?}; expected \"trigger\" or \"trigger[arg, ...]\""))?;
        let name = raw_name.trim().to_ascii_lowercase();
        let args: Vec<String> =
            raw_args.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
        if args.is_empty() {
            return Err(format!("on: {name}[...] requires at least one argument"));
        }
        (name, args)
    } else {
        (entry.trim().to_ascii_lowercase(), Vec::new())
    };

    if name == "heating" {
        return Ok(Trigger::Heating(args));
    }
    if !args.is_empty() {
        return Err(format!("on: trigger {name:?} does not accept arguments"));
    }

    match name.as_str() {
        "error" => Ok(Trigger::Error),
        "paused" => Ok(Trigger::Paused),
        "homing" => Ok(Trigger::Homing),
        "display_activity" => Ok(Trigger::DisplayActivity),
        "printing" => Ok(Trigger::Printing),
        "complete" | "done" => Ok(Trigger::Complete),
        "cancelled" => Ok(Trigger::Cancelled),
        "busy" => Ok(Trigger::Busy),
        "ready" | "idle" => Ok(Trigger::Ready),
        "standby" => Ok(Trigger::Standby),
        "disconnected" => Ok(Trigger::Disconnected),
        _ => Err(format!(
            "on: unknown printer trigger {entry:?}; expected one of: error, paused, homing, heating, heating[<heater>], display_activity, printing, complete, cancelled, busy, ready, standby, disconnected"
        )),
    }
}

fn parse_thermometer(table: &Map<String, Value>) -> Result<ThermometerConfig, String> {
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
    let background = parse_background(table, colors.first().copied().unwrap_or(Color::DEFAULT_COOL))?;
    let orientation = parse_optional_orientation(table)?;

    Ok(ThermometerConfig { heater, min_temp, max_temp, colors, background, orientation })
}

fn parse_optional_orientation(table: &Map<String, Value>) -> Result<Option<BarOrientation>, String> {
    match table.get("orientation") {
        None => Ok(None),
        Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("horizontal") => Ok(Some(BarOrientation::Horizontal)),
        Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("vertical") => Ok(Some(BarOrientation::Vertical)),
        Some(other) => Err(format!("orientation: expected \"horizontal\" or \"vertical\", got {other}")),
    }
}

fn parse_background(table: &Map<String, Value>, default: Color) -> Result<Color, String> {
    let base = match table.get("background") {
        None => default,
        Some(Value::String(s)) => Color::parse(s)?,
        Some(other) => return Err(format!("background: expected a hex color string, got {other}")),
    };
    let bg_brightness = parse_percent(table, "background_brightness", DEFAULT_BACKGROUND_BRIGHTNESS)?;
    Ok(base.dimmed(f64::from(bg_brightness) / 100.0))
}

/// Looks up one of the built-in 8×8 pixel icons by name.
pub fn builtin_icon(name: &str) -> Option<IconBitmap> {
    let rows: [&str; 8] = match name.trim().to_ascii_lowercase().as_str() {
        "flame" => ["...#....", "..##....", "..###...", ".#####..", ".#####..", "###.###.", "###.###.", ".#####.."],
        "snowflake" => ["#..##..#", ".#.##.#.", "..####..", "########", "########", "..####..", ".#.##.#.", "#..##..#"],
        "check" => ["........", ".......#", "......##", ".....##.", ".#..##..", ".####...", "..##....", "........"],
        "pause" => ["........", ".##..##.", ".##..##.", ".##..##.", ".##..##.", ".##..##.", ".##..##.", "........"],
        "play" => ["........", ".##.....", ".####...", ".######.", ".######.", ".####...", ".##.....", "........"],
        "home" => ["...##...", "..####..", ".######.", "########", ".######.", ".##..##.", ".##..##.", ".######."],
        "alert" => ["...##...", "..####..", ".##..##.", ".##..##.", ".######.", ".###.##.", "########", "........"],
        _ => return None,
    };
    parse_sprite_rows(&rows.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()).ok()
}

fn parse_sprite_rows(rows: &[String]) -> Result<IconBitmap, String> {
    if rows.is_empty() {
        return Err("sprite must contain at least one row".into());
    }
    let width = rows[0].chars().count();
    if width == 0 {
        return Err("sprite rows must not be empty".into());
    }
    let width_u16 = u16::try_from(width).map_err(|_| "sprite is too wide".to_owned())?;
    let height_u16 = u16::try_from(rows.len()).map_err(|_| "sprite is too tall".to_owned())?;
    let mut pixels = Vec::with_capacity(width * rows.len());
    for (y, row) in rows.iter().enumerate() {
        if row.chars().count() != width {
            return Err(format!("sprite row {y} has length {}, expected {width}", row.chars().count()));
        }
        for ch in row.chars() {
            match ch {
                '#' => pixels.push(true),
                '.' => pixels.push(false),
                other => return Err(format!("sprite contains invalid character {other:?}; use '#' and '.'")),
            }
        }
    }
    Ok(IconBitmap { width: width_u16, height: height_u16, pixels })
}

fn parse_icon(table: &Map<String, Value>) -> Result<IconConfig, String> {
    let icon_val = table.get("icon");
    let sprite_val = table.get("sprite");
    let bitmap = match (icon_val, sprite_val) {
        (Some(_), Some(_)) => return Err("icon: set either icon or sprite, not both".into()),
        (None, None) => return Err("icon: either icon or sprite is required".into()),
        (Some(v), None) => {
            let name = v.as_str().ok_or_else(|| "icon: must be a string".to_owned())?;
            builtin_icon(name).ok_or_else(|| {
                format!(
                    "unknown built-in icon {name:?}; expected one of: flame, snowflake, check, pause, play, home, alert"
                )
            })?
        }
        (None, Some(v)) => {
            let arr = v.as_array().ok_or_else(|| "sprite: must be an array of row strings".to_owned())?;
            let mut rows = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| "sprite: each row must be a string".to_owned())?;
                rows.push(s.to_owned());
            }
            parse_sprite_rows(&rows)?
        }
    };

    let color = parse_single_color(table, Color::WHITE)?;
    let background = parse_background(table, Color::BLACK)?;
    let period_secs = match parse_optional_nonneg_f64(table, "period")? {
        None => None,
        Some(p) if p > 0.0 => Some(p),
        Some(_) => return Err("period must be greater than 0".into()),
    };

    Ok(IconConfig { bitmap, color, background, period_secs })
}

fn parse_text(table: &Map<String, Value>) -> Result<TextConfig, String> {
    let text = table
        .get("text")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| "text: text string is required".to_owned())?;
    let color = parse_single_color(table, Color::WHITE)?;
    let background = parse_background(table, Color::BLACK)?;
    let scroll = match table.get("scroll") {
        None => TextScroll::Auto,
        Some(Value::Bool(true)) => TextScroll::Always,
        Some(Value::Bool(false)) => TextScroll::Never,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "auto" => TextScroll::Auto,
            "true" => TextScroll::Always,
            "false" => TextScroll::Never,
            other => return Err(format!("scroll: invalid value {other:?}; expected \"auto\", true, or false")),
        },
        Some(other) => return Err(format!("scroll: expected \"auto\" or a boolean, got {other}")),
    };
    let align = match table.get("align") {
        None => TextAlign::Center,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "left" => TextAlign::Left,
            "center" => TextAlign::Center,
            "right" => TextAlign::Right,
            other => {
                return Err(format!("align: invalid value {other:?}; expected \"left\", \"center\", or \"right\""));
            }
        },
        Some(other) => return Err(format!("align: expected \"left\", \"center\", or \"right\", got {other}")),
    };
    let period_secs = match parse_optional_nonneg_f64(table, "period")? {
        None => 3.0,
        Some(p) if p > 0.0 => p,
        Some(_) => return Err("period must be greater than 0".into()),
    };
    Ok(TextConfig { text, color, background, scroll, align, period_secs })
}

fn parse_bar_graph(table: &Map<String, Value>) -> Result<BarGraphConfig, String> {
    let arr =
        table.get("bars").and_then(Value::as_array).ok_or_else(|| "bar_graph: bars array is required".to_owned())?;
    if arr.is_empty() {
        return Err("bar_graph: bars must contain at least one entry".into());
    }
    let mut bars = Vec::with_capacity(arr.len());
    for item in arr {
        let name = item
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "bar_graph: each bar source must be a non-empty string".to_owned())?;
        if name.eq_ignore_ascii_case("progress") {
            bars.push(BarGraphSource::Progress);
        } else {
            bars.push(BarGraphSource::Heater(name.to_owned()));
        }
    }
    let colors = parse_colors(table, vec![Color::DEFAULT_COOL, Color::DEFAULT_HOT])?;
    let background = parse_background(table, colors.first().copied().unwrap_or(Color::DEFAULT_COOL))?;
    Ok(BarGraphConfig { bars, colors, background })
}

fn parse_optional_color(table: &Map<String, Value>, key: &str, default: Color) -> Result<Color, String> {
    match table.get(key) {
        None => Ok(default),
        Some(Value::String(s)) => Color::parse(s),
        Some(other) => Err(format!("{key}: expected a hex color string, got {other}")),
    }
}

fn parse_homing_axes(table: &Map<String, Value>) -> Result<HomingAxesConfig, String> {
    let axes = match table.get("axes") {
        None => "xyz".to_owned(),
        Some(Value::String(s)) => {
            let clean: String = s.trim().to_ascii_lowercase().chars().filter(|c| c.is_ascii_alphabetic()).collect();
            if clean.is_empty() {
                return Err("homing_axes: axes must contain at least one axis letter".into());
            }
            clean
        }
        Some(other) => return Err(format!("homing_axes: axes must be a string, got {other}")),
    };
    let unhomed_color = parse_optional_color(table, "unhomed_color", Color::new_const(0x22, 0x22, 0x22))?;
    let homing_color = parse_optional_color(table, "homing_color", Color::new_const(0x00, 0xcc, 0xff))?;
    let homed_color = parse_optional_color(table, "homed_color", Color::new_const(0x00, 0xff, 0x44))?;
    let background = parse_background(table, Color::BLACK)?;
    let period_secs = match parse_optional_nonneg_f64(table, "period")? {
        None => 0.4,
        Some(p) if p > 0.0 => p,
        Some(_) => return Err("homing_axes: period must be greater than 0".into()),
    };
    let underline = parse_optional_bool(table, "underline")?.unwrap_or(true);
    Ok(HomingAxesConfig { axes, unhomed_color, homing_color, homed_color, background, period_secs, underline })
}

fn parse_wled_effect(table: &Map<String, Value>) -> Result<WledEffectConfig, String> {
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
    Ok(WledEffectConfig { effect, palette, colors, speed, intensity })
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

fn parse_optional_percent(table: &Map<String, Value>, key: &str) -> Result<Option<u8>, String> {
    match table.get(key) {
        None => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .filter(|&v| v <= 100)
            .map(|v| Some(v as u8))
            .ok_or_else(|| format!("{key}: expected an integer 0..=100, got {n}")),
        Some(other) => Err(format!("{key}: expected an integer 0..=100, got {other}")),
    }
}

fn parse_percent(table: &Map<String, Value>, key: &str, default: u8) -> Result<u8, String> {
    Ok(parse_optional_percent(table, key)?.unwrap_or(default))
}

fn parse_optional_bool(table: &Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match table.get(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(other) => Err(format!("{key}: expected true or false, got {other}")),
    }
}

fn parse_bool(table: &Map<String, Value>, key: &str, default: bool) -> Result<bool, String> {
    Ok(parse_optional_bool(table, key)?.unwrap_or(default))
}

fn parse_period(table: &Map<String, Value>) -> Result<f64, String> {
    match parse_optional_nonneg_f64(table, "period")? {
        None => Ok(DEFAULT_PERIOD_SECS),
        Some(p) if p > 0.0 => Ok(p),
        Some(_) => Err("period must be greater than 0".into()),
    }
}

fn parse_optional_nonneg_f64(table: &Map<String, Value>, key: &str) -> Result<Option<f64>, String> {
    match table.get(key) {
        None => Ok(None),
        Some(v) => Ok(Some(orrery_agent::duration::parse_duration(key, v)?.as_secs_f64())),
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
    }

    #[test]
    fn parses_reusable_animations_and_scenes_with_overrides() {
        let toml = r##"
[lighting.controller.Case]
host = "192.168.1.50"
segments = { Left = [0, 10], Right = [10, 20] }

[lighting.animation.soft_breathe]
type = "breathe"
color = "#0066ff"
period = 3.0

[lighting.animation.bed_temp]
type = "thermometer"
heater = "heater_bed"

[lighting.scene.ready]
on = "ready"
transition = 2.0
brightness = 60
"Case.Left" = "soft_breathe"
"Case.Right" = "soft_breathe"

[lighting.scene.standby]
on = ["standby", "disconnected"]
transition = 3.0
"Case.Left" = { animation = "soft_breathe", brightness = 15 }
"Case.Right" = { type = "solid", color = "#112233", brightness = 10 }

[lighting.scene.complete]
on = "complete"
duration = 120
next = "standby"
"Case" = { type = "solid", color = "#00cc66", brightness = 40 }
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.controllers["case"].segments.len(), 2);

        let ready = &cfg.scenes["ready"];
        assert_eq!(ready.on, vec![Trigger::Ready]);
        assert_eq!(ready.bindings.len(), 2);
        assert_eq!(ready.bindings[0].applied.brightness, 60);
        assert_eq!(ready.bindings[0].applied.transition_secs, 2.0);

        let standby = &cfg.scenes["standby"];
        assert_eq!(standby.bindings[0].applied.brightness, 15);
        assert_eq!(standby.bindings[1].applied.brightness, 10);

        // Whole-controller "Case" expands to both defined segments ("left", "right").
        let complete = &cfg.scenes["complete"];
        assert_eq!(complete.duration_secs, Some(120.0));
        assert_eq!(complete.next.as_deref(), Some("standby"));
        assert_eq!(complete.bindings.len(), 2);
        assert_eq!(complete.bindings[0].target.segment.as_deref(), Some("left"));
        assert_eq!(complete.bindings[1].target.segment.as_deref(), Some("right"));
    }

    #[test]
    fn rejects_parent_and_segment_in_same_scene() {
        let toml = r##"
[lighting.controller.case]
host = "192.168.1.50"
segments = { left = [0, 10], right = [10, 20] }

[lighting.scene.bad]
"case" = { type = "solid", color = "#ff0000" }
"case.left" = { type = "solid", color = "#00ff00" }
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(!cfg.scenes.contains_key("bad"));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("both controller \"case\" and a segment"));
    }

    #[test]
    fn parses_heating_trigger_arguments_and_rejects_invalid_syntax() {
        let bad = r##"
[lighting.controller.case]
host = "192.168.1.50"

[lighting.scene.empty_arg]
on = "heating[]"
"case" = { type = "solid", color = "#ff4400" }

[lighting.scene.unexpected_arg]
on = "ready[heater_bed]"
"case" = { type = "solid", color = "#ff4400" }
"##;
        let (cfg, warnings) = parse_toml_file(bad).unwrap();
        assert!(!cfg.scenes.contains_key("empty_arg"));
        assert!(!cfg.scenes.contains_key("unexpected_arg"));
        assert_eq!(warnings.len(), 2);

        let ok = r##"
[lighting.controller.case]
host = "192.168.1.50"

[lighting.scene.heating_any]
on = "heating"
"case" = { type = "solid", color = "#ff4400" }

[lighting.scene.heating_bed]
on = "heating[heater_bed]"
"case" = { type = "solid", color = "#ff4400" }

[lighting.scene.heating_both]
on = "heating[heater_bed, extruder]"
"case" = { type = "solid", color = "#ff0000" }
"##;
        let (cfg, warnings) = parse_toml_file(ok).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.scenes["heating_any"].on, vec![Trigger::Heating(Vec::new())]);
        assert_eq!(cfg.scenes["heating_bed"].on, vec![Trigger::Heating(vec!["heater_bed".into()])]);
        assert_eq!(cfg.scenes["heating_both"].on, vec![Trigger::Heating(vec!["heater_bed".into(), "extruder".into()])]);
    }

    #[test]
    fn scales_background_brightness_on_effect_animations() {
        let toml = r##"
[lighting.controller.case]
host = "192.168.1.50"

[lighting.animation.chase_default_bg]
type = "chase"
color = "#0066ff"

[lighting.animation.chase_dim_bg]
type = "chase"
color = "#0066ff"
background = "#ff0000"
background_brightness = 20

[lighting.animation.blink_default_bg_bri]
type = "blink"
background = "#646464"
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");

        let AnimationKind::Chase(default_chase) = &cfg.animations["chase_default_bg"].kind else { panic!() };
        assert_eq!(default_chase.background, Color::BLACK);

        let AnimationKind::Chase(dim_chase) = &cfg.animations["chase_dim_bg"].kind else { panic!() };
        assert_eq!(dim_chase.background, Color::new(51, 0, 0));

        let AnimationKind::Blink(blink) = &cfg.animations["blink_default_bg_bri"].kind else { panic!() };
        assert_eq!(blink.background, Color::new(15, 15, 15));
    }

    #[test]
    fn parses_ip_and_hostname_controller_endpoints() {
        let toml = r##"
[lighting.controller.ip]
host = "192.168.1.50"

[lighting.controller.mdns]
host = "wled-case.local:8080"

[lighting.controller.dns]
host = "wled-case.home.lan"

[lighting.controller.lcd]
backend = "klipper"
device = "neopixel LCD"
segments = { screen = [0, 2], dial = [2, 3] }

[lighting.controller.bad]
host = "http://192.168.1.50"
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert_eq!(
            cfg.controllers["ip"].backend,
            BackendKind::Wled {
                endpoint: ControllerEndpoint::Ip("192.168.1.50:80".parse().unwrap()),
                preset: None,
                matrix: None,
            }
        );
        assert_eq!(
            cfg.controllers["mdns"].backend,
            BackendKind::Wled {
                endpoint: ControllerEndpoint::Hostname { host: "wled-case.local".into(), port: 8080 },
                preset: None,
                matrix: None,
            }
        );
        assert_eq!(
            cfg.controllers["dns"].backend,
            BackendKind::Wled {
                endpoint: ControllerEndpoint::Hostname { host: "wled-case.home.lan".into(), port: 80 },
                preset: None,
                matrix: None,
            }
        );
        assert_eq!(cfg.controllers["lcd"].backend, BackendKind::Klipper { device: "neopixel LCD".into() });
        assert_eq!(cfg.controllers["lcd"].segments.len(), 2);
        assert!(!cfg.controllers.contains_key("bad"));
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn parses_human_readable_durations_for_period_transition_and_duration() {
        let toml = r##"
[lighting.controller.case]
host = "192.168.1.50"

[lighting.animation.fast_blink]
type = "blink"
period = "250ms"
transition = "50ms"

[lighting.scene.alert]
duration = "1m30s"
transition = "0.5s"
"case" = "fast_blink"
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let AnimationKind::Blink(b) = &cfg.animations["fast_blink"].kind else { panic!() };
        assert!((b.period_secs - 0.25).abs() < 1e-6);
        assert!((cfg.animations["fast_blink"].transition_secs.unwrap() - 0.05).abs() < 1e-6);
        assert_eq!(cfg.scenes["alert"].duration_secs, Some(90.0));
        assert_eq!(cfg.scenes["alert"].transition_secs, Some(0.5));
    }

    #[test]
    fn parses_and_validates_controller_preset_options() {
        let ok = r##"
[lighting.controller.case]
host = "192.168.1.50"
preset_slot = 1
preset_scene = "boot_glow"

[lighting.scene.boot_glow]
"case" = { type = "solid", color = "#003366", brightness = 20 }
"##;
        let (cfg, warnings) = parse_toml_file(ok).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            cfg.controllers["case"].backend,
            BackendKind::Wled {
                endpoint: ControllerEndpoint::Ip("192.168.1.50:80".parse().unwrap()),
                preset: Some(ControllerPreset { slot: 1, scene: "boot_glow".into(), autoboot: true }),
                matrix: None,
            }
        );

        let missing_scene = r##"
[lighting.controller.case]
host = "192.168.1.50"
preset_slot = 1
"##;
        let (cfg, warnings) = parse_toml_file(missing_scene).unwrap();
        assert!(!cfg.controllers.contains_key("case"));
        assert!(warnings[0].contains("requires preset_scene"));
    }

    #[test]
    fn parses_builtin_and_custom_sprite_icons() {
        let ok = r####"
[lighting.controller.panel]
host = "192.168.1.50"
matrix = [32, 8]
segments = { icon = [0, 0, 8, 8], custom = [8, 0, 16, 8] }

[lighting.scene.alert]
"panel.icon" = { type = "icon", icon = "flame", color = "#ff4400", period = "1s" }
"panel.custom" = { type = "icon", sprite = [".#.", "###", ".#."], color = "#00ff00", background = "#102030", background_brightness = 50 }
"####;
        let (cfg, warnings) = parse_toml_file(ok).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let AnimationKind::Icon(flame) = &cfg.scenes["alert"].bindings[0].applied.kind else { panic!() };
        assert_eq!(flame.bitmap.width, 8);
        assert_eq!(flame.bitmap.height, 8);
        assert_eq!(flame.period_secs, Some(1.0));
        let AnimationKind::Icon(custom) = &cfg.scenes["alert"].bindings[1].applied.kind else { panic!() };
        assert_eq!(custom.bitmap.width, 3);
        assert_eq!(custom.bitmap.height, 3);
        assert_eq!(custom.background, Color::new(8, 16, 24));

        let bad = r###"
[lighting.animation.bad_icon]
type = "icon"
icon = "unknown_icon"

[lighting.animation.bad_sprite]
type = "icon"
sprite = ["##", "#"]
"###;
        let (cfg, warnings) = parse_toml_file(bad).unwrap();
        assert!(cfg.animations.is_empty());
        assert_eq!(warnings.len(), 2);
    }

    #[test]
    fn parses_text_and_bar_graph_configs() {
        let toml = r##"
[lighting.controller.panel]
host = "192.168.1.50"
matrix = [32, 8]
segments = { info = [8, 0, 32, 8], meters = [0, 0, 8, 8] }

[lighting.scene.printing]
"panel.info" = { type = "text", text = "{progress}%", color = "#ffffff", scroll = "auto", align = "right", period = "4s" }
"panel.meters" = { type = "bar_graph", bars = ["heater_bed", "extruder", "progress"], colors = ["#0066ff", "#ff2200"] }
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let AnimationKind::Text(t) = &cfg.scenes["printing"].bindings[0].applied.kind else { panic!() };
        assert_eq!(t.text, "{progress}%");
        assert_eq!(t.scroll, TextScroll::Auto);
        assert_eq!(t.align, TextAlign::Right);
        assert_eq!(t.period_secs, 4.0);
        let AnimationKind::BarGraph(bg) = &cfg.scenes["printing"].bindings[1].applied.kind else { panic!() };
        assert_eq!(
            bg.bars,
            vec![
                BarGraphSource::Heater("heater_bed".into()),
                BarGraphSource::Heater("extruder".into()),
                BarGraphSource::Progress,
            ]
        );

        let bad = r##"
[lighting.animation.bad_text]
type = "text"

[lighting.animation.bad_bars]
type = "bar_graph"
bars = []
"##;
        let (cfg, warnings) = parse_toml_file(bad).unwrap();
        assert!(cfg.animations.is_empty());
        assert_eq!(warnings.len(), 2);
    }

    #[test]
    fn parses_through_blank_and_clamps_minimum_transition() {
        let toml = r##"
[lighting.controller.case]
host = "192.168.1.50"

[lighting.scene.fade_swap]
through_blank = true
transition = "100ms"
"case" = { type = "solid", color = "#ffffff" }

[lighting.scene.auto_short]
transition = "100ms"
"case" = { type = "solid", color = "#0000ff" }

[lighting.scene.long_swap]
through_blank = true
transition = "2s"
"case" = { type = "solid", color = "#00ff00" }
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.scenes["fade_swap"].through_blank, Some(true));
        assert_eq!(cfg.scenes["fade_swap"].bindings[0].applied.through_blank, Some(true));
        assert!(
            (cfg.scenes["fade_swap"].bindings[0].applied.transition_secs - MIN_THROUGH_BLANK_TRANSITION_SECS).abs()
                < 1e-9
        );
        assert_eq!(cfg.scenes["auto_short"].through_blank, None);
        assert!((cfg.scenes["auto_short"].bindings[0].applied.transition_secs - 0.1).abs() < 1e-9);
        assert!((cfg.scenes["long_swap"].bindings[0].applied.transition_secs - 2.0).abs() < 1e-9);
    }

    #[test]
    fn parses_wled_preset_whole_controller_only() {
        let ok = r##"
[lighting.controller.panel]
host = "192.168.1.50"
matrix = [32, 8]
segments = { icon = [0, 0, 8, 8], info = [8, 0, 32, 8] }

[lighting.scene.idle]
on = "standby"
"panel" = { type = "wled_preset", preset = 6 }
"##;
        let (cfg, warnings) = parse_toml_file(ok).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.scenes["idle"].bindings.len(), 1);
        assert_eq!(cfg.scenes["idle"].bindings[0].target, Target::parse("panel").unwrap());
        assert_eq!(
            cfg.scenes["idle"].bindings[0].applied.kind,
            AnimationKind::WledPreset(WledPresetConfig { preset: 6 })
        );

        let bad_seg = r##"
[lighting.controller.panel]
host = "192.168.1.50"
segments = { a = [0, 8] }

[lighting.scene.idle]
"panel.a" = { type = "wled_preset", preset = 6 }
"##;
        let (cfg, warnings) = parse_toml_file(bad_seg).unwrap();
        assert!(!cfg.scenes.contains_key("idle"));
        assert!(warnings[0].contains("whole controller"));
    }

    #[test]
    fn parses_homing_axes_config_with_defaults_and_overrides() {
        let toml = r##"
[lighting.controller.panel]
host = "192.168.1.50"
matrix = [32, 8]
segments = { info = [8, 0, 32, 8] }

[lighting.scene.homing]
on = "homing"
"panel.info" = { type = "homing_axes", axes = "xy", homing_color = "#ffaa00", homed_color = "#00ff00", period = "500ms", underline = false }
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let AnimationKind::HomingAxes(ha) = &cfg.scenes["homing"].bindings[0].applied.kind else {
            panic!("expected HomingAxes");
        };
        assert_eq!(ha.axes, "xy");
        assert_eq!(ha.homing_color, Color::new_const(0xff, 0xaa, 0x00));
        assert_eq!(ha.homed_color, Color::new_const(0x00, 0xff, 0x00));
        assert!((ha.period_secs - 0.5).abs() < 1e-6);
        assert!(!ha.underline);
    }
}
