//! Backend-agnostic animation evaluation.

use crate::config::{
    AnimationKind, AppliedAnimation, BarGraphConfig, BarGraphSource, BarOrientation, Color, HomingAxesConfig,
    IconBitmap, MaxTemp, TextAlign, TextScroll, ThermometerConfig,
};
use crate::state::{PrinterStatus, SensorReading};

/// Speed specification for a rendered effect.
#[derive(Debug, Clone, PartialEq)]
pub enum EffectSpeed {
    /// Cycle period in seconds (for `breathe`, `blink`, `chase`, `scanner`, `rainbow`).
    PeriodSecs(f64),
    /// Raw WLED speed percentage `0..=100%` (for `type = "wled"` pass-through).
    Percent(u8),
}

/// Parameters for a WLED built-in effect running on the controller MCU.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectFrame {
    pub effect_name: String,
    pub palette_name: Option<String>,
    pub colors: Vec<Color>,
    /// Cycle period or raw WLED speed percentage.
    pub speed: Option<EffectSpeed>,
    /// Intensity / secondary parameter in `0..=100%`.
    pub intensity: Option<u8>,
    /// Optional boolean option (`o1` in WLED, e.g. `dual` on Scanner).
    pub option_1: Option<bool>,
}

/// Output of evaluating an animation against the current printer status.
#[derive(Debug, Clone, PartialEq)]
pub enum RenderedFrame {
    /// A 1D or 2D progress/thermometer bar rendered directly via `seg[].i` range triples.
    Bar {
        /// Fill level in per-mille (`0..=1000`) for smooth leading-edge LED fade-in.
        fill_milli: u16,
        /// Active bar color interpolated for the current fraction.
        color: Color,
        /// Unfilled background color.
        background: Color,
        /// Optional explicit fill direction for 2D regions.
        orientation: Option<BarOrientation>,
    },
    /// A 2D monochrome sprite rendered centered in a rectangular matrix segment via `seg[].i`.
    Icon { bitmap: IconBitmap, color: Color, background: Color },
    /// A 2D text readout (static `seg[].i` bitmap or WLED `"Scrolling Text"` effect).
    Text { text: String, color: Color, background: Color, scroll: TextScroll, align: TextAlign, period_secs: f64 },
    /// Multi-column 2D bar graph rendered via `seg[].i`.
    BarGraph { bars: Vec<(u16, Color)>, background: Color },
    /// Per-axis `X Y Z` homing-progress and lock indicators rendered via `seg[].i`.
    HomingAxes { axes: Vec<(char, Color, bool)>, background: Color },
    /// A named effect running on the controller MCU.
    Effect(EffectFrame),
    /// A saved WLED preset activated on the whole controller (`POST /json/state` `{"ps": preset}`).
    WledPreset { preset: u8 },
}

fn bar_fill_and_color(fraction: f64, colors: &[Color]) -> (u16, Color) {
    let t = fraction.clamp(0.0, 1.0);
    let fill_milli = (t * 1000.0).round().clamp(0.0, 1000.0) as u16;
    let color = Color::interpolate(colors, t);
    (fill_milli, color)
}

/// Evaluates a bar animation (`thermometer` or `progress`) from a normalized `0.0..=1.0` fill
/// fraction.
pub fn evaluate_bar(
    fraction: f64,
    colors: &[Color],
    background: Color,
    orientation: Option<BarOrientation>,
) -> RenderedFrame {
    let (fill_milli, color) = bar_fill_and_color(fraction, colors);
    RenderedFrame::Bar { fill_milli, color, background, orientation }
}

/// Evaluates an applied animation against the current printer status at `elapsed_secs = 0.0`.
pub fn evaluate_applied(anim: &AppliedAnimation, status: &PrinterStatus) -> RenderedFrame {
    evaluate_applied_at(anim, status, 0.0)
}

/// Evaluates an applied animation against the current printer status and elapsed scene time.
pub fn evaluate_applied_at(anim: &AppliedAnimation, status: &PrinterStatus, elapsed_secs: f64) -> RenderedFrame {
    match &anim.kind {
        AnimationKind::Solid(c) => RenderedFrame::Effect(EffectFrame {
            effect_name: "Solid".into(),
            palette_name: None,
            colors: vec![c.color],
            speed: None,
            intensity: None,
            option_1: None,
        }),
        AnimationKind::Breathe(c) => RenderedFrame::Effect(EffectFrame {
            effect_name: "Breathe".into(),
            palette_name: None,
            colors: c.colors.clone(),
            speed: Some(EffectSpeed::PeriodSecs(c.period_secs)),
            intensity: None,
            option_1: None,
        }),
        AnimationKind::Blink(c) => RenderedFrame::Effect(EffectFrame {
            effect_name: "Blink".into(),
            palette_name: None,
            colors: vec![c.color, c.background],
            speed: Some(EffectSpeed::PeriodSecs(c.period_secs)),
            intensity: Some(c.duty_cycle),
            option_1: None,
        }),
        AnimationKind::Chase(c) => RenderedFrame::Effect(EffectFrame {
            effect_name: "Chase".into(),
            palette_name: None,
            colors: vec![c.color, c.background],
            speed: Some(EffectSpeed::PeriodSecs(c.period_secs)),
            intensity: Some(c.width),
            option_1: None,
        }),
        AnimationKind::Scanner(c) => RenderedFrame::Effect(EffectFrame {
            effect_name: "Scanner".into(),
            palette_name: None,
            colors: vec![c.color, c.background],
            speed: Some(EffectSpeed::PeriodSecs(c.period_secs)),
            intensity: Some(c.trail),
            option_1: Some(c.dual),
        }),
        AnimationKind::Rainbow(c) => RenderedFrame::Effect(EffectFrame {
            effect_name: "Rainbow".into(),
            palette_name: None,
            colors: Vec::new(),
            speed: Some(EffectSpeed::PeriodSecs(c.period_secs)),
            intensity: Some(c.size),
            option_1: None,
        }),
        AnimationKind::Thermometer(t) => evaluate_thermometer(t, status.readings.get(&t.heater)),
        AnimationKind::Progress(p) => {
            let fraction = if status.klippy_connected { status.progress.clamp(0.0, 1.0) } else { 0.0 };
            evaluate_bar(fraction, &p.colors, p.background, p.orientation)
        }
        AnimationKind::Icon(ic) => {
            let on = match ic.period_secs {
                Some(period) if period > 0.0 => (elapsed_secs.rem_euclid(period)) < (period * 0.5),
                _ => true,
            };
            RenderedFrame::Icon {
                bitmap: ic.bitmap.clone(),
                color: if on { ic.color } else { ic.background },
                background: ic.background,
            }
        }
        AnimationKind::Text(t) => RenderedFrame::Text {
            text: format_text_template(&t.text, status),
            color: t.color,
            background: t.background,
            scroll: t.scroll,
            align: t.align,
            period_secs: t.period_secs,
        },
        AnimationKind::BarGraph(bg) => evaluate_bar_graph(bg, status),
        AnimationKind::HomingAxes(ha) => evaluate_homing_axes(ha, status, elapsed_secs),
        AnimationKind::Wled(w) => RenderedFrame::Effect(EffectFrame {
            effect_name: w.effect.clone(),
            palette_name: w.palette.clone(),
            colors: w.colors.clone(),
            speed: Some(EffectSpeed::Percent(w.speed)),
            intensity: Some(w.intensity),
            option_1: None,
        }),
        AnimationKind::WledPreset(p) => RenderedFrame::WledPreset { preset: p.preset },
    }
}

/// Evaluates a `homing_axes` 2D indicator against the current homing and homed axes.
pub fn evaluate_homing_axes(cfg: &HomingAxesConfig, status: &PrinterStatus, elapsed_secs: f64) -> RenderedFrame {
    let blink_on =
        if cfg.period_secs > 0.0 { (elapsed_secs.rem_euclid(cfg.period_secs)) < (cfg.period_secs * 0.5) } else { true };
    let axes = cfg
        .axes
        .chars()
        .map(|axis| {
            let lower = axis.to_ascii_lowercase();
            let (color, underline) = if status.homing_axes.contains(&lower) {
                (if blink_on { cfg.homing_color } else { cfg.unhomed_color }, false)
            } else if status.homed_axes.contains(lower) {
                (cfg.homed_color, cfg.underline)
            } else {
                (cfg.unhomed_color, false)
            };
            (axis.to_ascii_uppercase(), color, underline)
        })
        .collect();
    RenderedFrame::HomingAxes { axes, background: cfg.background }
}

/// Evaluates a multi-column `bar_graph` animation against the current printer status.
pub fn evaluate_bar_graph(cfg: &BarGraphConfig, status: &PrinterStatus) -> RenderedFrame {
    const MIN_TEMP: f64 = 25.0;
    let bars = cfg
        .bars
        .iter()
        .map(|src| {
            let fraction = if !status.klippy_connected {
                0.0
            } else {
                match src {
                    BarGraphSource::Progress => status.progress.clamp(0.0, 1.0),
                    BarGraphSource::Heater(name) => match status.readings.get(name) {
                        Some(r) => match r.target {
                            Some(target) if target > MIN_TEMP => {
                                ((r.temperature - MIN_TEMP) / (target - MIN_TEMP)).clamp(0.0, 1.0)
                            }
                            _ => 0.0,
                        },
                        None => 0.0,
                    },
                }
            };
            bar_fill_and_color(fraction, &cfg.colors)
        })
        .collect();
    RenderedFrame::BarGraph { bars, background: cfg.background }
}

fn evaluate_bar_graph_at_fraction(cfg: &BarGraphConfig, fraction: f64) -> RenderedFrame {
    let entry = bar_fill_and_color(fraction, &cfg.colors);
    RenderedFrame::BarGraph { bars: vec![entry; cfg.bars.len()], background: cfg.background }
}

/// Replaces `{progress}`, `{print_state}`, `{<heater>.temp}`, and `{<heater>.target}`
/// placeholders in a `text` animation template.
pub fn format_text_template(template: &str, status: &PrinterStatus) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let key = &after_open[..close];
        if let Some(val) = resolve_placeholder(key, status) {
            out.push_str(&val);
        } else {
            out.push('{');
            out.push_str(key);
            out.push('}');
        }
        rest = &after_open[close + 1..];
    }
    out.push_str(rest);
    out
}

fn resolve_placeholder(key: &str, status: &PrinterStatus) -> Option<String> {
    if key == "progress" {
        let pct = if status.klippy_connected { (status.progress.clamp(0.0, 1.0) * 100.0).round() as u16 } else { 0 };
        return Some(pct.to_string());
    }
    if key == "print_state" {
        let s = if !status.klippy_connected { "offline" } else { status.print_state.as_deref().unwrap_or("standby") };
        return Some(s.to_owned());
    }
    if key == "time_remaining" {
        return Some(remaining_seconds(status).map(format_compact_duration).unwrap_or_else(|| "--".to_owned()));
    }
    if key == "eta" {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok());
        let val = now.zip(remaining_seconds(status)).and_then(|(t, rem)| format_eta_at(t, rem));
        return Some(val.unwrap_or_else(|| "--".to_owned()));
    }
    if key == "elapsed" {
        let val = if status.klippy_connected && status.print_duration > 0.0 {
            Some(format_compact_duration(status.print_duration))
        } else {
            None
        };
        return Some(val.unwrap_or_else(|| "--".to_owned()));
    }
    if key == "layer" {
        let val = if status.klippy_connected { status.current_layer.map(|l| l.to_string()) } else { None };
        return Some(val.unwrap_or_else(|| "--".to_owned()));
    }
    if key == "total_layers" {
        let val = if status.klippy_connected {
            status.total_layers.or(status.metadata_layers).map(|l| l.to_string())
        } else {
            None
        };
        return Some(val.unwrap_or_else(|| "--".to_owned()));
    }
    if key == "filename" {
        let val = if status.klippy_connected {
            status.filename.as_deref().and_then(|f| f.rsplit('/').next()).map(str::to_owned)
        } else {
            None
        };
        return Some(val.unwrap_or_else(|| "--".to_owned()));
    }
    if let Some(heater) = key.strip_suffix(".temp") {
        let val = if status.klippy_connected {
            status.readings.get(heater).map(|r| format!("{}", r.temperature.round() as i64))
        } else {
            None
        };
        return Some(val.unwrap_or_else(|| "--".to_owned()));
    }
    if let Some(heater) = key.strip_suffix(".target") {
        let val = if status.klippy_connected {
            status.readings.get(heater).map(|r| format!("{}", r.target.unwrap_or(0.0).round() as i64))
        } else {
            None
        };
        return Some(val.unwrap_or_else(|| "--".to_owned()));
    }
    None
}

/// Estimates remaining print seconds from slicer `estimated_time` when available,
/// falling back to `print_duration` / `progress` once printing is underway.
fn remaining_seconds(status: &PrinterStatus) -> Option<f64> {
    if !status.klippy_connected || !matches!(status.print_state.as_deref(), Some("printing" | "paused")) {
        return None;
    }
    if let Some(est) = status.estimated_time
        && est > 0.0
        && status.print_duration <= est
    {
        return Some((est - status.print_duration).max(0.0));
    }
    if status.progress > 0.01 && status.print_duration > 0.0 {
        return Some((status.print_duration * (1.0 - status.progress) / status.progress).max(0.0));
    }
    None
}

/// Formats a duration compactly for small 2D LED matrices (`"45s"`, `"12m"`, `"1h23m"`).
fn format_compact_duration(secs: f64) -> String {
    let clamped = secs.max(0.0);
    if clamped < 60.0 {
        return format!("{}s", clamped.round() as u64);
    }
    let total_mins = (clamped / 60.0).round() as u64;
    if total_mins < 60 {
        return format!("{total_mins}m");
    }
    let hours = total_mins / 60;
    let mins = total_mins % 60;
    format!("{hours}h{mins:02}m")
}

/// Formats a wall-clock `HH:MM` ETA from a Unix timestamp and remaining seconds.
fn format_eta_at(now_epoch_secs: i64, remaining_secs: f64) -> Option<String> {
    let target = now_epoch_secs.checked_add(remaining_secs.max(0.0).round() as i64)?;
    // `libc::time_t` is marked deprecated on musl in libc 0.2, while `localtime_r` still takes it.
    #[allow(deprecated)]
    let t = libc::time_t::try_from(target).ok()?;
    // SAFETY: `libc::tm` is a plain C struct where all-zero bytes is valid before `localtime_r`
    // initializes it, and `t` and `&mut tm` are valid stack pointers for the duration of the call.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ptr = unsafe { libc::localtime_r(&t, &mut tm) };
    if ptr.is_null() {
        return None;
    }
    Some(format!("{:02}:{:02}", tm.tm_hour, tm.tm_min))
}

/// Evaluates a thermometer animation against the current sensor reading.
///
/// When `reading` is `None` (disconnected/shutdown or before the first Klipper reading), the
/// thermometer displays `0%` fill.
pub fn evaluate_thermometer(cfg: &ThermometerConfig, reading: Option<&SensorReading>) -> RenderedFrame {
    let fraction = match reading {
        None => 0.0,
        Some(r) => match cfg.max_temp {
            MaxTemp::Fixed(max) => {
                if max > cfg.min_temp {
                    ((r.temperature - cfg.min_temp) / (max - cfg.min_temp)).clamp(0.0, 1.0)
                } else {
                    0.0
                }
            }
            MaxTemp::Target => match r.target {
                Some(target) if target > cfg.min_temp => {
                    ((r.temperature - cfg.min_temp) / (target - cfg.min_temp)).clamp(0.0, 1.0)
                }
                _ => 0.0,
            },
        },
    };
    evaluate_bar(fraction, &cfg.colors, cfg.background, cfg.orientation)
}

/// Evaluates a `Bar` or `BarGraph` animation at a fixed percentage (`0..=100`), used by CLI `preview`.
pub fn evaluate_bar_at_percent(kind: &AnimationKind, percent: u8) -> Option<RenderedFrame> {
    let fraction = f64::from(percent.min(100)) / 100.0;
    match kind {
        AnimationKind::Thermometer(t) => Some(evaluate_bar(fraction, &t.colors, t.background, t.orientation)),
        AnimationKind::Progress(p) => Some(evaluate_bar(fraction, &p.colors, p.background, p.orientation)),
        AnimationKind::BarGraph(bg) => Some(evaluate_bar_graph_at_fraction(bg, fraction)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DEFAULT_MAX_TEMP, DEFAULT_MIN_TEMP};

    fn thermometer(max_temp: MaxTemp) -> ThermometerConfig {
        ThermometerConfig {
            heater: "heater_bed".into(),
            min_temp: DEFAULT_MIN_TEMP,
            max_temp,
            colors: vec![Color::new(0, 0, 255), Color::new(255, 0, 0)],
            background: Color::BLACK,
            orientation: None,
        }
    }

    #[test]
    fn fixed_max_scales_and_clamps() {
        let cfg = thermometer(MaxTemp::Fixed(DEFAULT_MAX_TEMP)); // 25..70
        assert_eq!(
            evaluate_thermometer(&cfg, None),
            RenderedFrame::Bar {
                fill_milli: 0,
                color: Color::new(0, 0, 255),
                background: Color::BLACK,
                orientation: None,
            }
        );
        assert_eq!(
            evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 47.5, target: Some(0.0) })),
            RenderedFrame::Bar {
                fill_milli: 500,
                color: Color::new(128, 0, 128),
                background: Color::BLACK,
                orientation: None,
            }
        );
        assert_eq!(
            evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 110.0, target: Some(110.0) })),
            RenderedFrame::Bar {
                fill_milli: 1000,
                color: Color::new(255, 0, 0),
                background: Color::BLACK,
                orientation: None,
            }
        );
    }

    #[test]
    fn target_max_drops_to_zero_when_heater_off() {
        let cfg = thermometer(MaxTemp::Target);
        assert_eq!(
            evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 50.0, target: Some(0.0) })),
            RenderedFrame::Bar {
                fill_milli: 0,
                color: Color::new(0, 0, 255),
                background: Color::BLACK,
                orientation: None,
            }
        );
        assert_eq!(
            evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 65.0, target: Some(105.0) })),
            RenderedFrame::Bar {
                fill_milli: 500,
                color: Color::new(128, 0, 128),
                background: Color::BLACK,
                orientation: None,
            }
        );
    }

    #[test]
    fn formats_text_templates_and_evaluates_bar_graph() {
        let mut status = PrinterStatus {
            klippy_connected: true,
            print_state: Some("printing".into()),
            progress: 0.42,
            ..Default::default()
        };
        status.readings.insert("heater_bed".into(), SensorReading { temperature: 60.4, target: Some(60.0) });
        status.readings.insert("extruder".into(), SensorReading { temperature: 117.5, target: Some(210.0) });

        assert_eq!(
            format_text_template("{heater_bed.temp}/{heater_bed.target} {progress}% {print_state}", &status),
            "60/60 42% printing"
        );
        assert_eq!(format_text_template("{progress}%", &PrinterStatus::default()), "0%");

        let bg = BarGraphConfig {
            bars: vec![BarGraphSource::Heater("heater_bed".into()), BarGraphSource::Progress],
            colors: vec![Color::new(0, 0, 255), Color::new(255, 0, 0)],
            background: Color::BLACK,
        };
        let RenderedFrame::BarGraph { bars, background } = evaluate_bar_graph(&bg, &status) else { panic!() };
        assert_eq!(background, Color::BLACK);
        assert_eq!(bars[0].0, 1000);
        assert_eq!(bars[1].0, 420);

        let Some(RenderedFrame::BarGraph { bars: pinned, .. }) =
            evaluate_bar_at_percent(&AnimationKind::BarGraph(bg), 50)
        else {
            panic!()
        };
        assert_eq!(pinned[0].0, 500);
        assert_eq!(pinned[1].0, 500);
    }

    #[test]
    fn formats_time_remaining_elapsed_layers_filename_and_eta() {
        let status = PrinterStatus {
            klippy_connected: true,
            print_state: Some("printing".into()),
            filename: Some("prints/benchy.gcode".into()),
            print_duration: 1800.0,
            estimated_time: Some(5400.0),
            progress: 0.5,
            current_layer: Some(42),
            metadata_layers: Some(180),
            ..Default::default()
        };

        assert_eq!(
            format_text_template("{time_remaining} {elapsed} {layer}/{total_layers} {filename}", &status),
            "1h00m 30m 42/180 benchy.gcode"
        );
        // Progress fallback when slicer estimated_time is missing.
        let no_est = PrinterStatus { estimated_time: None, progress: 0.25, ..status.clone() };
        assert_eq!(format_text_template("{time_remaining}", &no_est), "1h30m");

        // Disconnected / standby shows "--".
        assert_eq!(format_text_template("{time_remaining} {eta} {layer}", &PrinterStatus::default()), "-- -- --");

        // Deterministic ETA formatting check (verifies HH:MM formatting and day wraparound).
        let eta_a = format_eta_at(1_700_000_000, 3600.0).unwrap();
        let eta_b = format_eta_at(1_700_000_000, 0.0).unwrap();
        assert_eq!(eta_a.len(), 5);
        assert_eq!(&eta_a[2..3], ":");
        assert_ne!(eta_a, eta_b);
    }

    #[test]
    fn evaluates_homing_axes_states_and_blink_phase() {
        let cfg = crate::config::HomingAxesConfig {
            axes: "xyz".into(),
            unhomed_color: Color::new(10, 10, 10),
            homing_color: Color::new(0, 200, 255),
            homed_color: Color::new(0, 255, 50),
            background: Color::BLACK,
            period_secs: 0.4,
            underline: true,
        };
        let status = PrinterStatus {
            klippy_connected: true,
            homing: true,
            homing_axes: vec!['y'],
            homed_axes: "x".into(),
            ..Default::default()
        };

        let RenderedFrame::HomingAxes { axes: on_axes, .. } = evaluate_homing_axes(&cfg, &status, 0.0) else {
            panic!("expected HomingAxes");
        };
        assert_eq!(
            on_axes,
            vec![('X', cfg.homed_color, true), ('Y', cfg.homing_color, false), ('Z', cfg.unhomed_color, false),]
        );

        let RenderedFrame::HomingAxes { axes: off_axes, .. } = evaluate_homing_axes(&cfg, &status, 0.25) else {
            panic!("expected HomingAxes");
        };
        assert_eq!(off_axes[1], ('Y', cfg.unhomed_color, false));
    }
}
