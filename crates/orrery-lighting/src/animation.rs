//! Backend-agnostic animation evaluation.

use crate::config::{Color, MaxTemp, ThermometerConfig};

/// Live temperature reading for a Klipper heater or passive temperature sensor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SensorReading {
    pub temperature: f64,
    pub target: Option<f64>,
}

/// Quantized output of a thermometer animation ready to send to a backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThermometerFrame {
    /// Fill level in integer percent (`0..=100`).
    pub percent: u8,
    /// Active bar color interpolated for the current temperature fraction.
    pub color: Color,
    /// Unfilled background color.
    pub background: Color,
}

/// Evaluates a thermometer animation against the current sensor reading.
///
/// When `reading` is `None` (disconnected/shutdown or before the first Klipper reading), the
/// thermometer displays `0%` fill.
pub fn evaluate_thermometer(cfg: &ThermometerConfig, reading: Option<&SensorReading>) -> ThermometerFrame {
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
    ThermometerFrame { percent, color, background: cfg.background }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DEFAULT_BRIGHTNESS, DEFAULT_MAX_TEMP, DEFAULT_MIN_TEMP, DEFAULT_TRANSITION_SECS};

    fn thermometer(max_temp: MaxTemp) -> ThermometerConfig {
        ThermometerConfig {
            heater: "heater_bed".into(),
            min_temp: DEFAULT_MIN_TEMP,
            max_temp,
            colors: vec![Color::new(0, 0, 255), Color::new(255, 0, 0)],
            background: Color::BLACK,
            brightness: DEFAULT_BRIGHTNESS,
            reverse: false,
            transition_secs: DEFAULT_TRANSITION_SECS,
        }
    }

    #[test]
    fn fixed_max_scales_and_clamps() {
        let cfg = thermometer(MaxTemp::Fixed(DEFAULT_MAX_TEMP)); // 25..70
        let off = evaluate_thermometer(&cfg, None);
        assert_eq!(off.percent, 0);
        assert_eq!(off.color, Color::new(0, 0, 255));

        let cold = evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 20.0, target: Some(0.0) }));
        assert_eq!(cold.percent, 0);

        let mid = evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 47.5, target: Some(0.0) }));
        assert_eq!(mid.percent, 50);
        assert_eq!(mid.color, Color::new(128, 0, 128));

        let hot = evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 110.0, target: Some(110.0) }));
        assert_eq!(hot.percent, 100);
        assert_eq!(hot.color, Color::new(255, 0, 0));
    }

    #[test]
    fn target_max_drops_to_zero_when_heater_off() {
        let cfg = thermometer(MaxTemp::Target);
        let idle = evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 50.0, target: Some(0.0) }));
        assert_eq!(idle.percent, 0);

        let passive = evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 50.0, target: None }));
        assert_eq!(passive.percent, 0);

        let heating = evaluate_thermometer(&cfg, Some(&SensorReading { temperature: 65.0, target: Some(105.0) }));
        assert_eq!(heating.percent, 50);
    }
}
