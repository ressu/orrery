//! Backend-agnostic animation evaluation.

use crate::config::{AnimationConfig, AnimationKind, Color, MaxTemp, ThermometerConfig};
use crate::state::{PrinterStatus, SensorReading};

/// Parameters for a WLED built-in effect running on the controller MCU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectFrame {
    pub effect_name: String,
    pub palette_name: Option<String>,
    pub colors: Vec<Color>,
    /// Speed in `0..=100%`.
    pub speed: Option<u8>,
    /// Intensity / secondary parameter in `0..=100%`.
    pub intensity: Option<u8>,
    /// Optional boolean option (`o1` in WLED, e.g. `dual` on Scanner).
    pub option_1: Option<bool>,
}

/// Output of evaluating an animation against the current printer status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderedFrame {
    /// A 1D progress/thermometer bar rendered directly via `seg[].i` range triples.
    Bar {
        /// Fill level in integer percent (`0..=100`).
        percent: u8,
        /// Active bar color interpolated for the current fraction.
        color: Color,
        /// Unfilled background color.
        background: Color,
    },
    /// A named effect running on the controller MCU.
    Effect(EffectFrame),
}

/// Evaluates any configured animation against the current printer status.
pub fn evaluate_animation(anim: &AnimationConfig, status: &PrinterStatus) -> RenderedFrame {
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
            speed: Some(c.speed),
            intensity: None,
            option_1: None,
        }),
        AnimationKind::Blink(c) => RenderedFrame::Effect(EffectFrame {
            effect_name: "Blink".into(),
            palette_name: None,
            colors: vec![c.color, c.background],
            speed: Some(c.speed),
            intensity: Some(c.duty_cycle),
            option_1: None,
        }),
        AnimationKind::Chase(c) => RenderedFrame::Effect(EffectFrame {
            effect_name: "Chase".into(),
            palette_name: None,
            colors: vec![c.color, c.background],
            speed: Some(c.speed),
            intensity: Some(c.width),
            option_1: None,
        }),
        AnimationKind::Scanner(c) => RenderedFrame::Effect(EffectFrame {
            effect_name: "Scanner".into(),
            palette_name: None,
            colors: vec![c.color, c.background],
            speed: Some(c.speed),
            intensity: Some(c.trail),
            option_1: Some(c.dual),
        }),
        AnimationKind::Rainbow(c) => RenderedFrame::Effect(EffectFrame {
            effect_name: "Rainbow".into(),
            palette_name: None,
            colors: Vec::new(),
            speed: Some(c.speed),
            intensity: Some(c.size),
            option_1: None,
        }),
        AnimationKind::Thermometer(t) => evaluate_thermometer(t, status.readings.get(&t.heater)),
        AnimationKind::Progress(p) => {
            let fraction = if status.klippy_connected { status.progress.clamp(0.0, 1.0) } else { 0.0 };
            let percent = (fraction * 100.0).round().clamp(0.0, 100.0) as u8;
            let color = Color::interpolate(&p.colors, fraction);
            RenderedFrame::Bar { percent, color, background: p.background }
        }
        AnimationKind::Wled(w) => RenderedFrame::Effect(EffectFrame {
            effect_name: w.effect.clone(),
            palette_name: w.palette.clone(),
            colors: w.colors.clone(),
            speed: Some(w.speed),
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
    let percent = (fraction * 100.0).round().clamp(0.0, 100.0) as u8;
    let color = Color::interpolate(&cfg.colors, fraction);
    RenderedFrame::Bar { percent, color, background: cfg.background }
}

/// Evaluates a `Bar` animation at a fixed percentage (`0..=100`), used by CLI `preview`.
pub fn evaluate_bar_at_percent(anim: &AnimationConfig, percent: u8) -> Option<RenderedFrame> {
    let pct = percent.min(100);
    let fraction = f64::from(pct) / 100.0;
    match &anim.kind {
        AnimationKind::Thermometer(t) => Some(RenderedFrame::Bar {
            percent: pct,
            color: Color::interpolate(&t.colors, fraction),
            background: t.background,
        }),
        AnimationKind::Progress(p) => Some(RenderedFrame::Bar {
            percent: pct,
            color: Color::interpolate(&p.colors, fraction),
            background: p.background,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        CommonVisual, DEFAULT_BRIGHTNESS, DEFAULT_MAX_TEMP, DEFAULT_MIN_TEMP, DEFAULT_TRANSITION_SECS,
    };

    fn thermometer(max_temp: MaxTemp) -> ThermometerConfig {
        ThermometerConfig {
            heater: "heater_bed".into(),
            min_temp: DEFAULT_MIN_TEMP,
            max_temp,
            colors: vec![Color::new(0, 0, 255), Color::new(255, 0, 0)],
            background: Color::BLACK,
            visual: CommonVisual {
                brightness: DEFAULT_BRIGHTNESS,
                reverse: false,
                transition_secs: DEFAULT_TRANSITION_SECS,
            },
        }
    }

    #[test]
    fn fixed_max_scales_and_clamps() {
        let cfg = thermometer(MaxTemp::Fixed(DEFAULT_MAX_TEMP)); // 25..70
        assert_eq!(
            evaluate_thermometer(&cfg, None),
            RenderedFrame::Bar { percent: 0, color: Color::new(0, 0, 255), background: Color::BLACK }
        );

        assert_eq!(
            evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 20.0, target: Some(0.0) })),
            RenderedFrame::Bar { percent: 0, color: Color::new(0, 0, 255), background: Color::BLACK }
        );

        assert_eq!(
            evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 47.5, target: Some(0.0) })),
            RenderedFrame::Bar { percent: 50, color: Color::new(128, 0, 128), background: Color::BLACK }
        );

        assert_eq!(
            evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 110.0, target: Some(110.0) })),
            RenderedFrame::Bar { percent: 100, color: Color::new(255, 0, 0), background: Color::BLACK }
        );
    }

    #[test]
    fn target_max_drops_to_zero_when_heater_off() {
        let cfg = thermometer(MaxTemp::Target);
        assert_eq!(
            evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 50.0, target: Some(0.0) })),
            RenderedFrame::Bar { percent: 0, color: Color::new(0, 0, 255), background: Color::BLACK }
        );
        assert_eq!(
            evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 50.0, target: None })),
            RenderedFrame::Bar { percent: 0, color: Color::new(0, 0, 255), background: Color::BLACK }
        );
        assert_eq!(
            evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 65.0, target: Some(105.0) })),
            RenderedFrame::Bar { percent: 50, color: Color::new(128, 0, 128), background: Color::BLACK }
        );
    }
}
