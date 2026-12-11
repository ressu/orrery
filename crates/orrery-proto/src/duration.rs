//! Human-readable duration parsing and formatting for configs, agent configs, and logs.

use std::time::Duration;

use serde_json::Value;

/// Parses a non-negative duration from a JSON number (seconds) or a human-readable string such as
/// `"200ms"`, `"0.2s"`, `"1m30s"`, `"2h15m"`, `"1d"`, or `"1w"` (bare numeric strings default to
/// seconds).
pub fn parse_duration(key: &str, value: &Value) -> Result<Duration, String> {
    match value {
        Value::Number(n) => {
            let secs = n.as_f64().ok_or_else(|| format!("{key}: expected a duration, got {value}"))?;
            if !secs.is_finite() || secs < 0.0 {
                return Err(format!("{key}: expected a non-negative duration, got {value}"));
            }
            Duration::try_from_secs_f64(secs).map_err(|_| format!("{key}: duration {value} is out of range"))
        }
        Value::String(s) => parse_duration_str(s).map_err(|e| format!("{key}: {e}")),
        other => Err(format!(
            "{key}: expected seconds or duration string (like \"200ms\", \"1.5s\", \"1m30s\", \"7d\"), got {other}"
        )),
    }
}

/// Parses a human-readable duration string (`"200ms"`, `"0.2s"`, `"1m30s"`, `"1m 30s"`, `"1w"`, `"2.5"`).
pub fn parse_duration_str(input: &str) -> Result<Duration, String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("duration string can't be empty".into());
    }
    if let Ok(secs) = s.parse::<f64>() {
        if !secs.is_finite() || secs < 0.0 {
            return Err(format!("expected a non-negative duration, got {input:?}"));
        }
        return Duration::try_from_secs_f64(secs).map_err(|_| format!("duration {input:?} is out of range"));
    }

    let mut total_secs = 0.0_f64;
    let mut rest = s;
    let mut parsed_any = false;

    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let num_end = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .ok_or_else(|| format!("missing unit in duration {input:?} (use ms, s, m, h, d, or w)"))?;
        if num_end == 0 {
            return Err(format!("expected a number in duration {input:?}"));
        }
        let num_str = &rest[..num_end];
        let num: f64 = num_str.parse().map_err(|_| format!("invalid number {num_str:?} in duration {input:?}"))?;
        if !num.is_finite() || num < 0.0 {
            return Err(format!("expected a non-negative duration, got {input:?}"));
        }

        let after_num = rest[num_end..].trim_start();
        let unit_end = after_num.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(after_num.len());
        let unit = &after_num[..unit_end];
        let mult = match unit.to_ascii_lowercase().as_str() {
            "ms" => 0.001,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            "d" => 86_400.0,
            "w" => 7.0 * 86_400.0,
            _ => {
                return Err(format!("unknown duration unit {unit:?} in {input:?} (expected ms, s, m, h, d, or w)"));
            }
        };
        total_secs += num * mult;
        rest = &after_num[unit_end..];
        parsed_any = true;
    }

    if !parsed_any || !total_secs.is_finite() {
        return Err(format!("invalid duration {input:?}"));
    }
    Duration::try_from_secs_f64(total_secs).map_err(|_| format!("duration {input:?} is out of range"))
}

/// Formats a [`Duration`] for human-readable logs and warnings:
/// - `< 1s`: `"200ms"`
/// - `1s..60s`: `"2s"`, `"1.5s"`
/// - `>= 60s`: `"1m30s"`, `"2h5m"`, `"1d3h"`
pub fn format_duration(d: Duration) -> String {
    if d.as_secs() == 0 {
        return format!("{}ms", d.as_millis());
    }
    if d.as_secs() < 60 {
        let secs = d.as_secs_f64();
        let rounded = (secs * 100.0).round() / 100.0;
        let s = format!("{rounded:.2}");
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        return format!("{trimmed}s");
    }

    let total_secs = d.as_secs();
    let days = total_secs / 86_400;
    let hours = (total_secs % 86_400) / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;

    let mut out = String::new();
    if days > 0 {
        out.push_str(&format!("{days}d"));
    }
    if hours > 0 {
        out.push_str(&format!("{hours}h"));
    }
    if mins > 0 {
        out.push_str(&format!("{mins}m"));
    }
    if secs > 0 {
        out.push_str(&format!("{secs}s"));
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_numeric_and_human_readable_durations() {
        assert_eq!(parse_duration("d", &json!(2.5)).unwrap(), Duration::from_millis(2500));
        assert_eq!(parse_duration("d", &json!("200ms")).unwrap(), Duration::from_millis(200));
        assert_eq!(parse_duration("d", &json!("0.2s")).unwrap(), Duration::from_millis(200));
        assert_eq!(parse_duration("d", &json!("1m30s")).unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("d", &json!("1h 5m 10s")).unwrap(), Duration::from_secs(3910));
        assert_eq!(parse_duration("d", &json!("1d")).unwrap(), Duration::from_secs(86_400));
        assert_eq!(parse_duration("d", &json!("1w")).unwrap(), Duration::from_secs(7 * 86_400));
        assert_eq!(parse_duration("d", &json!("2w 1d")).unwrap(), Duration::from_secs(15 * 86_400));
        assert_eq!(parse_duration("d", &json!("3.5")).unwrap(), Duration::from_millis(3500));

        assert!(parse_duration("d", &json!(-1.0)).is_err());
        assert!(parse_duration("d", &json!("10x")).is_err());
        assert!(parse_duration("d", &json!("")).is_err());
    }

    #[test]
    fn formats_durations_cleanly() {
        assert_eq!(format_duration(Duration::from_millis(0)), "0ms");
        assert_eq!(format_duration(Duration::from_millis(123)), "123ms");
        assert_eq!(format_duration(Duration::from_millis(1500)), "1.5s");
        assert_eq!(format_duration(Duration::from_secs(10)), "10s");
        assert_eq!(format_duration(Duration::from_secs(60)), "1m");
        assert_eq!(format_duration(Duration::from_secs(90)), "1m30s");
        assert_eq!(format_duration(Duration::from_secs(3665)), "1h1m5s");
        assert_eq!(format_duration(Duration::from_secs(90_061)), "1d1h1m1s");
    }
}
