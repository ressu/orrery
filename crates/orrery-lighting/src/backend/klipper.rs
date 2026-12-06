//! Klipper-attached LED backend (`[neopixel ...]`, `[dotstar ...]`, `[led ...]`) driven silently
//! via the optional `[orrery]` Klipper extras module (`printer.orrery.led_info` and
//! `printer.orrery.set_led`).

use serde_json::{Value, json};

use crate::animation::{RenderedFrame, evaluate_applied};
use crate::config::{AnimationKind, AppliedAnimation, Color, ControllerConfig, SegmentBounds, Target};
use crate::state::PrinterStatus;

/// One animation resolved to concrete 0-based LED indices on a Klipper LED chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KlipperBoundSegment {
    pub bounds: SegmentBounds,
    pub brightness: u8,
    pub reverse: bool,
}

/// Queries Klipper's `[orrery]` extras endpoint for the LED chain length.
pub async fn fetch_led_count(agent: &orrery_agent::Agent, led: &str) -> Result<u16, String> {
    match agent.call("printer.orrery.led_info", json!({ "led": led })).await {
        Ok(reply) => reply
            .get("count")
            .and_then(Value::as_u64)
            .and_then(|v| u16::try_from(v).ok())
            .filter(|&c| c > 0)
            .ok_or_else(|| format!("printer.orrery.led_info returned invalid count for {led:?}: {reply}")),
        Err(orrery_agent::Error::Rpc { code: -32601, .. }) => Err(format!(
            "Klipper does not expose orrery/led_info for {led:?} (install klipper/orrery.py and add [orrery] to printer.cfg)"
        )),
        Err(e) => Err(format!("printer.orrery.led_info failed for {led:?}: {e}")),
    }
}

/// Sends `[start, stop, color]` updates silently to Klipper via `printer.orrery.set_led`.
pub async fn send_led_updates(agent: &orrery_agent::Agent, led: &str, updates: &[Value]) -> Result<(), String> {
    if updates.is_empty() {
        return Ok(());
    }
    agent
        .call("printer.orrery.set_led", json!({ "led": led, "updates": updates }))
        .await
        .map(drop)
        .map_err(|e| format!("printer.orrery.set_led failed for {led:?}: {e}"))
}

/// Resolves a controller's active target bindings into concrete Klipper LED index ranges.
pub fn bind_klipper_segments(
    controller: &ControllerConfig,
    bindings: &[(&Target, &AppliedAnimation)],
    led_count: u16,
) -> (Vec<KlipperBoundSegment>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut out = Vec::with_capacity(bindings.len());

    for (target, applied) in bindings {
        let (start, stop) = match &target.segment {
            Some(seg_name) => match controller.segments.get(seg_name) {
                Some(&SegmentBounds::Linear { start, stop }) => (start, stop),
                Some(&SegmentBounds::Rect { .. }) => {
                    warnings.push(format!(
                        "Lighting controller {}: Klipper backend does not support 2D rect segment {seg_name:?}",
                        controller.name
                    ));
                    continue;
                }
                None => {
                    warnings
                        .push(format!("Lighting controller {}: segment {seg_name:?} is not defined", controller.name));
                    continue;
                }
            },
            None => (0, led_count),
        };
        if stop > led_count {
            warnings.push(format!(
                "Lighting controller {}: target {:?} ends at {} but {led_count} LEDs are present",
                controller.name, target.segment, stop
            ));
            continue;
        }
        out.push(KlipperBoundSegment {
            bounds: SegmentBounds::linear(start, stop),
            brightness: applied.brightness,
            reverse: applied.reverse,
        });
    }

    (out, warnings)
}

/// Renders active bindings into `printer.orrery.set_led` update entries (`{start, stop, color}`).
pub fn render_klipper_updates(
    bound: &[KlipperBoundSegment],
    applied: &[AppliedAnimation],
    status: &PrinterStatus,
    blink_phase_on: bool,
) -> (Vec<Value>, Vec<String>) {
    let mut updates = Vec::new();
    let mut warnings = Vec::new();

    for (seg, anim) in bound.iter().zip(applied.iter()) {
        let SegmentBounds::Linear { start, stop } = seg.bounds else { continue };
        match &anim.kind {
            AnimationKind::Solid(c) => {
                updates.push(range_update(start, stop, c.color, seg.brightness));
            }
            AnimationKind::Blink(c) => {
                let color = if blink_phase_on { c.color } else { c.background };
                updates.push(range_update(start, stop, color, seg.brightness));
            }
            AnimationKind::Thermometer(_) | AnimationKind::Progress(_) => {
                if let RenderedFrame::Bar { fill_milli, color, background, .. } = evaluate_applied(anim, status) {
                    push_bar_updates(&mut updates, (start, stop), seg, fill_milli, color, background);
                }
            }
            other => {
                let kind_name = match other {
                    AnimationKind::Breathe(_) => "breathe",
                    AnimationKind::Chase(_) => "chase",
                    AnimationKind::Scanner(_) => "scanner",
                    AnimationKind::Rainbow(_) => "rainbow",
                    AnimationKind::Icon(_) => "icon",
                    AnimationKind::Text(_) => "text",
                    AnimationKind::BarGraph(_) => "bar_graph",
                    AnimationKind::HomingAxes(_) => "homing_axes",
                    AnimationKind::Wled(_) => "wled",
                    AnimationKind::WledPreset(_) => "wled_preset",
                    _ => "unknown",
                };
                warnings.push(format!(
                    "Klipper LED backend does not animate {kind_name:?} ({}); use solid, progress, thermometer, or blink",
                    anim.label
                ));
            }
        }
    }

    (updates, warnings)
}

fn push_bar_updates(
    updates: &mut Vec<Value>,
    (start, stop): (u16, u16),
    seg: &KlipperBoundSegment,
    fill_milli: u16,
    color: Color,
    background: Color,
) {
    let reverse = seg.reverse;
    let brightness = seg.brightness;
    let len = stop.saturating_sub(start);
    if len == 0 {
        return;
    }
    let scaled = (f64::from(fill_milli.min(1000)) / 1000.0) * f64::from(len);
    let full = (scaled.floor() as u16).min(len);
    let rem = scaled - f64::from(full);
    let partial = (full < len && rem > 0.01).then(|| Color::interpolate(&[background, color], rem));

    if !reverse {
        let s = start;
        if full > 0 {
            updates.push(range_update(s, s + full, color, brightness));
        }
        let mut bg_start = s + full;
        if let Some(mixed) = partial {
            updates.push(range_update(bg_start, bg_start + 1, mixed, brightness));
            bg_start += 1;
        }
        if bg_start < stop {
            updates.push(range_update(bg_start, stop, background, brightness));
        }
    } else {
        let e = stop;
        let full_start = e - full;
        let mut bg_stop = full_start;
        if let Some(mixed) = partial {
            updates.push(range_update(full_start - 1, full_start, mixed, brightness));
            bg_stop = full_start - 1;
        }
        if start < bg_stop {
            updates.push(range_update(start, bg_stop, background, brightness));
        }
        if full > 0 {
            updates.push(range_update(full_start, e, color, brightness));
        }
    }
}

fn range_update(start: u16, stop: u16, color: Color, brightness: u8) -> Value {
    let factor = (f64::from(brightness.min(100)) / 100.0) / 255.0;
    let round4 = |c: u8| ((f64::from(c) * factor) * 10_000.0).round() / 10_000.0;
    json!({
        "start": start,
        "stop": stop,
        "color": [round4(color.r), round4(color.g), round4(color.b), 0.0],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_toml_file;

    #[test]
    fn renders_solid_blink_and_progress_for_klipper_leds() {
        let toml = r##"
[lighting.controller.lcd]
backend = "klipper"
device = "neopixel LCD"
segments = { screen = [0, 2], dial = [2, 3] }

[lighting.scene.ready]
on = "ready"
"lcd.screen" = { type = "solid", color = "#ffffff", brightness = 50 }
"lcd.dial" = { type = "blink", color = "#ff0000", background = "#000000" }
"##;
        let (cfg, warnings) = parse_toml_file(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");

        let ctrl = &cfg.controllers["lcd"];
        let scene = &cfg.scenes["ready"];
        let bindings: Vec<(&Target, &AppliedAnimation)> =
            scene.bindings.iter().map(|b| (&b.target, &b.applied)).collect();
        let (bound, bind_warnings) = bind_klipper_segments(ctrl, &bindings, 3);
        assert!(bind_warnings.is_empty(), "{bind_warnings:?}");

        let applied: Vec<AppliedAnimation> = bindings.iter().map(|(_, a)| (*a).clone()).collect();
        let (on_updates, warn1) = render_klipper_updates(&bound, &applied, &PrinterStatus::default(), true);
        assert!(warn1.is_empty(), "{warn1:?}");
        assert_eq!(on_updates[0], json!({"start": 0, "stop": 2, "color": [0.5, 0.5, 0.5, 0.0]}));
        assert_eq!(on_updates[1], json!({"start": 2, "stop": 3, "color": [1.0, 0.0, 0.0, 0.0]}));

        let (off_updates, _) = render_klipper_updates(&bound, &applied, &PrinterStatus::default(), false);
        assert_eq!(off_updates[1], json!({"start": 2, "stop": 3, "color": [0.0, 0.0, 0.0, 0.0]}));
    }
}
