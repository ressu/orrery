//! Human-readable duration parsing and formatting for configs, agent configs, and logs.

use std::time::Duration;

use jiff::{SignedDuration, Span, SpanRelativeTo};
use serde_json::Value;

/// Parses a non-negative duration from a JSON number (seconds) or a human-readable string such as
/// `"200ms"`, `"0.2s"`, `"1m30s"`, `"2h15m"`, `"1d"`, or `"1w"` (bare numeric strings default to
/// seconds).
pub fn parse_duration(key: &str, value: &Value) -> Result<Duration, String> {
    match value {
        Value::Number(n) => {
            let secs = n.as_f64().ok_or_else(|| format!("{key}: expected a duration, got {value}"))?;
            secs_f64_to_duration(secs).map_err(|e| format!("{key}: {e}"))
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
        return secs_f64_to_duration(secs);
    }

    let span: Span = s.parse().map_err(|e| format!("invalid duration {input:?}: {e}"))?;
    if span.is_negative() {
        return Err(format!("expected a non-negative duration, got {input:?}"));
    }
    let signed = span
        .to_duration(SpanRelativeTo::days_are_24_hours())
        .map_err(|e| format!("invalid duration {input:?}: {e}"))?;
    Duration::try_from(signed).map_err(|_| format!("duration {input:?} is out of range"))
}

fn secs_f64_to_duration(secs: f64) -> Result<Duration, String> {
    if !secs.is_finite() || secs < 0.0 {
        return Err(format!("expected a non-negative duration, got {secs}"));
    }
    Duration::try_from_secs_f64(secs).map_err(|_| format!("duration {secs} is out of range"))
}

/// Formats a [`Duration`] for human-readable logs and warnings using Jiff's friendly format.
pub fn format_duration(d: Duration) -> String {
    match SignedDuration::try_from(d) {
        Ok(sd) => format!("{sd:#}"),
        Err(_) => format!("{d:?}"),
    }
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
        assert_eq!(parse_duration("d", &json!("500us")).unwrap(), Duration::from_micros(500));
        assert_eq!(parse_duration("d", &json!("2 hours, 30 minutes")).unwrap(), Duration::from_secs(9000));

        assert!(parse_duration("d", &json!(-1.0)).is_err());
        assert!(parse_duration("d", &json!("-1s")).is_err());
        assert!(parse_duration("d", &json!("10x")).is_err());
        assert!(parse_duration("d", &json!("")).is_err());
        assert!(parse_duration("d", &json!("1mo")).is_err());
    }

    #[test]
    fn formats_durations_cleanly() {
        assert_eq!(format_duration(Duration::from_millis(0)), "0s");
        assert_eq!(format_duration(Duration::from_millis(123)), "123ms");
        assert_eq!(format_duration(Duration::from_millis(1500)), "1s 500ms");
        assert_eq!(format_duration(Duration::from_secs(10)), "10s");
        assert_eq!(format_duration(Duration::from_secs(60)), "1m");
        assert_eq!(format_duration(Duration::from_secs(90)), "1m 30s");
        assert_eq!(format_duration(Duration::from_secs(3665)), "1h 1m 5s");
        assert_eq!(format_duration(Duration::from_secs(90_061)), "25h 1m 1s");
    }
}
