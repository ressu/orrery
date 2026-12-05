//! Backend-agnostic animation evaluation.

use crate::config::{AnimationKind, AppliedAnimation, BarOrientation, Color, IconBitmap, MaxTemp, ThermometerConfig};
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
    /// A named effect running on the controller MCU.
    Effect(EffectFrame),
}

/// Evaluates a bar animation (`thermometer` or `progress`) from a normalized `0.0..=1.0` fill
/// fraction.
pub fn evaluate_bar(
    fraction: f64,
    colors: &[Color],
    background: Color,
    orientation: Option<BarOrientation>,
) -> RenderedFrame {
    let t = fraction.clamp(0.0, 1.0);
    let fill_milli = (t * 1000.0).round().clamp(0.0, 1000.0) as u16;
    let color = Color::interpolate(colors, t);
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
        AnimationKind::Wled(w) => RenderedFrame::Effect(EffectFrame {
            effect_name: w.effect.clone(),
            palette_name: w.palette.clone(),
            colors: w.colors.clone(),
            speed: Some(EffectSpeed::Percent(w.speed)),
            intensity: Some(w.intensity),
            option_1: None,
        }),
    }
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

/// Evaluates a `Bar` animation at a fixed percentage (`0..=100`), used by CLI `preview`.
pub fn evaluate_bar_at_percent(kind: &AnimationKind, percent: u8) -> Option<RenderedFrame> {
    let fraction = f64::from(percent.min(100)) / 100.0;
    match kind {
        AnimationKind::Thermometer(t) => Some(evaluate_bar(fraction, &t.colors, t.background, t.orientation)),
        AnimationKind::Progress(p) => Some(evaluate_bar(fraction, &p.colors, p.background, p.orientation)),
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
}
