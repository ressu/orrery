# Lighting

Orrery's lighting agent (`orrery-lighting`) keeps lighting configuration separate from Klipper
while driving LED controllers over the local network. It supports curated human-readable
animations, automatic printer-state switching with priorities, Klipper macro triggers, and a CLI
`preview` command to test animations directly on your LEDs.

## Quick start

```toml
[lighting.controller.case]
backend = "wled"
host = "192.168.1.50"
segments = { bar = [0, 10], status = [10, 14] }

[lighting.animation.standby_glow]
target = "case.status"
type = "breathe"
color = "#0066ff"
speed = 35
brightness = 40

[lighting.animation.bed_thermometer]
target = "case.bar"
type = "thermometer"
heater = "heater_bed"
min_temp = 25.0
max_temp = 70.0
colors = ["#0066ff", "#ff2200"]
brightness = 50

[lighting.animation.print_progress]
target = "case.bar"
type = "progress"
colors = ["#0066ff", "#00cc66"]
brightness = 50

[lighting.state.heating]
animations = ["bed_thermometer", "standby_glow"]

[lighting.state.printing]
animations = ["print_progress", "standby_glow"]

[lighting.state.ready]
animations = ["standby_glow"]
```

---

## Controllers: `[lighting.controller.<name>]`

Each table defines one LED controller on the local network.

| Option | Default | What it does |
|---|---|---|
| `backend` | `"wled"` | Controller driver (`"wled"`, targeting stock WLED 0.15.x) |
| `host` | required | Controller IP address (optionally `ip:port`, default port `80`) |
| `port` | `80` | Optional HTTP port override |
| `segments` | none | Named LED ranges `{ name = [start, stop] }` (half-open `[start, stop)`) |

Stage 1/2 deploy segment and animation state live to WLED's RAM (`POST /json/state`) on connect,
reconnect, and state transitions, without saving presets to flash.

---

## Animations: `[lighting.animation.<name>]`

Every animation shares these common options:

| Option | Default | What it does |
|---|---|---|
| `target` | required | `"<controller>"` (entire strip) or `"<controller>.<segment>"` |
| `type` | required | Animation type (see below) |
| `brightness` | `100` | Segment brightness in percent (`0`–`100`) |
| `reverse` | `false` | Flip animation / bar fill direction |
| `transition` | `0.5` | Transition time in seconds |

### Visual guide to animation types

| Type | Strip preview | Best used for |
|---|---|---|
| `solid` | `[██████████]` steady single color | Work lights, `ready`, `complete` |
| `breathe` | `[░░▒▒▓▓██▓▓▒▒░░]` smooth pulse | `standby`, `paused`, `ready` |
| `blink` | `[██████████] ⇄ [░░░░░░░░░░]` crisp flash | `error`, filament runout, alerts |
| `chase` | `[░░███░░░░░] → [░░░░░███░░]` moving pulse | `busy`, purging, loading |
| `scanner` | `[░▒▓██▓▒░░░] ⇄ [░░░▒▓██▓▒░]` back-and-forth sweep | `homing`, `meshing`, `leveling` |
| `rainbow` | `[R O Y G B I V]` cycling spectrum | Showcase, `complete` celebration |
| `thermometer` | `[██████░░░░]` bar + cool→hot color shift | `heating` bed/extruder |
| `progress` | `[████████░░]` live print completion bar | `printing` |
| `wled` | Any stock WLED effect by name | Advanced custom looks |

### `solid`

Steady single color across the segment.

| Option | Default | What it does |
|---|---|---|
| `color` | `"#ffffff"` | Hex color (`#RRGGBB` or `#RGB`) |

### `breathe`

Smoothly pulses brightness up and down.

| Option | Default | What it does |
|---|---|---|
| `color` / `colors` | `["#ffffff"]` | Single color or color stops to cycle through |
| `speed` | `50` | Pulse speed (`0`–`100%`) |

### `blink`

Alternates between `color` and `background` at a steady cadence.

| Option | Default | What it does |
|---|---|---|
| `color` | `"#ff2200"` | Active flash color |
| `background` | `"#000000"` | Off-phase color |
| `speed` | `50` | Blink rate (`0`–`100%`) |
| `duty_cycle` | `50` | Percentage of each cycle spent on `color` (`0`–`100%`) |

### `chase`

Moves a lit pulse along the strip in one direction (flip with `reverse = true`).

| Option | Default | What it does |
|---|---|---|
| `color` | `"#0066ff"` | Pulse color |
| `background` | `"#000000"` | Unlit background color |
| `speed` | `50` | Travel speed (`0`–`100%`) |
| `width` | `30` | Pulse width (`0`–`100%`) |

### `scanner`

Sweeps a dot with a fading tail back and forth across the segment (Larson/Cylon scanner).

| Option | Default | What it does |
|---|---|---|
| `color` | `"#0066ff"` | Scanner color |
| `background` | `"#000000"` | Background color |
| `speed` | `50` | Sweep speed (`0`–`100%`) |
| `trail` | `50` | Tail decay length (`0`–`100%`) |
| `dual` | `false` | Mirror two scanners from opposite ends |

### `rainbow`

Cycles a rainbow across the segment.

| Option | Default | What it does |
|---|---|---|
| `speed` | `50` | Cycle speed (`0`–`100%`) |
| `size` | `50` | Wavelength/spread (`0`–`100%`) |

### `thermometer`

Fills the segment proportionally to a Klipper heater or temperature sensor, smoothly interpolating
`colors` from cool to hot.

| Option | Default | What it does |
|---|---|---|
| `heater` | required | Klipper heater or temperature sensor name (for example `"heater_bed"` or `"extruder"`) |
| `min_temp` | `25.0` | Temperature in °C corresponding to `0%` fill |
| `max_temp` | `70.0` | Temperature in °C corresponding to `100%` fill, or `"target"` to track the heater's active setpoint |
| `colors` | `["#0066ff", "#ff2200"]` | Cool → hot color stops (or `color = "#rrggbb"` for a single color) |
| `background` | `colors[0]` | Color for the unfilled portion of the strip (set `"#000000"` for off) |
| `background_brightness` | `15` | Intensity of the unfilled background (`0`–`100%` of segment `brightness`) |

Each new LED along the bar fades in smoothly as temperature rises. When Klipper is disconnected or
shut down (or when `max_temp = "target"` and the heater's target is `0`), the thermometer displays
`0%`.

### `progress`

Fills the segment proportionally to Klipper's active print progress (`virtual_sdcard.progress` /
`display_status.progress`).

| Option | Default | What it does |
|---|---|---|
| `colors` | `["#0066ff", "#00cc66"]` | Start → complete color stops (or `color = "#rrggbb"`) |
| `background` | `colors[0]` | Color for the unfilled portion of the strip (set `"#000000"` for off) |
| `background_brightness` | `15` | Intensity of the unfilled background (`0`–`100%` of segment `brightness`) |

### `wled` (advanced pass-through)

Use any stock WLED effect and palette by name when the curated types don't fit. Run
`orrery-lighting list-effects --host <ip>` to see the exact names supported by your controller.

| Option | Default | What it does |
|---|---|---|
| `effect` | required | Exact WLED effect name (for example `"Colorwaves"`, `"Candle"`) |
| `palette` | none | Optional WLED palette name (for example `"Lava"`, `"Ocean"`) |
| `colors` | `["#ffffff"]` | Up to 3 hex colors (`col[0..2]`) |
| `speed` | `50` | Effect speed (`0`–`100%`) |
| `intensity` | `50` | Effect intensity (`0`–`100%`) |

---

## Printer states & priorities: `[lighting.state.<name>]`

If no `[lighting.state.*]` tables are configured, every animation runs continuously (Stage 1
behavior). When you define `[lighting.state.*]`, `orrery-lighting` switches animations automatically
based on Klipper's status and any macro overrides.

For each target (`<controller>` or `<controller>.<segment>`), the **highest-priority active state**
that defines an animation for that target wins it. States that target different segments compose
cleanly (for example, `error` on `case.status` while `printing` stays on `case.bar`).

| Option | Default | What it does |
|---|---|---|
| `priority` | built-in default (see below) | Higher numbers win when multiple states are active |
| `animations` | required | List of animation names (or `animation = "..."` for one) |

### Built-in automatic states

| State name | Default priority | When it is active |
|---|---|---|
| `error` | `100` | Klippy shutdown/error (`webhooks.state` or `print_stats.state == "error"`) |
| `paused` | `80` | Print paused (`print_stats.state == "paused"` or `pause_resume.is_paused`) |
| `heating` | `60` | Any configured heater has `target > 0` and `temperature < target - 2.0` |
| `printing` | `50` | Print in progress (`print_stats.state == "printing"`) |
| `complete` (alias `done`) | `40` | Print finished (`print_stats.state == "complete"`) |
| `cancelled` | `40` | Print cancelled (`print_stats.state == "cancelled"`) |
| `busy` | `30` | Printer moving/executing (`idle_timeout.state == "Printing"`) |
| `ready` (alias `idle`) | `10` | Klippy ready (`idle_timeout.state == "Ready"`) |
| `standby` | `5` | Klippy idle timeout reached (`idle_timeout.state == "Idle"`) |
| `disconnected` | `0` | Klippy disconnected |

Custom state names (such as `meshing`, `homing`, `cleaning`, `filament_runout`) default to priority
`50` unless you set `priority`.

---

## Klipper macros & Orrery actions

`orrery-lighting` registers two Klipper remote methods (`lighting_set_state` and
`lighting_clear_state`) and two agent methods (`set_state` and `clear_state`, plus `GET /agent/lighting/status`).

### Calling from Klipper macros

Add thin wrapper macros in `printer.cfg` to trigger custom states like `meshing` or `cleaning`:

```ini
[gcode_macro LED_STATE]
gcode:
    {% set state = params.STATE|default("") %}
    {% if state %}
        {action_call_remote_method("lighting_set_state", state=state)}
    {% endif %}

[gcode_macro LED_CLEAR]
gcode:
    {% set state = params.STATE|default("") %}
    {% if state %}
        {action_call_remote_method("lighting_clear_state", state=state)}
    {% else %}
        {action_call_remote_method("lighting_clear_state", clear_all=True)}
    {% endif %}
```

Then call `LED_STATE STATE=meshing` before `BED_MESH_CALIBRATE` and `LED_CLEAR STATE=meshing` after
it completes; the strip automatically drops back to the highest active automatic state.

### Calling from Orrery buttons/actions

```toml
[agent.lighting.action.clean_on]
method = "set_state"
params = { state = "cleaning" }

[agent.lighting.action.clean_off]
method = "clear_state"
params = { state = "cleaning" }
```

---

## Previewing animations from the CLI

Test animations directly against a WLED controller without running Orrery or Klipper:

```bash
# Sweep a thermometer or progress bar from 0% to 100% over 5 seconds
orrery-lighting preview --config leds.toml --animation bed_thermometer

# Pin a bar animation at 65%
orrery-lighting preview --config leds.toml --animation bed_thermometer --percent 65

# Preview an entire state (for example meshing or printing)
orrery-lighting preview --config leds.toml --state meshing

# List the exact WLED effect and palette names on a controller (for type = "wled")
orrery-lighting list-effects --host 192.168.1.50
```

---

## How it runs

Lighting runs in a separate program, `orrery-lighting`, in the same folder as Orrery. Orrery starts
it automatically when any `[lighting.*]` table is configured in `orrery.toml`.

To keep a large lighting setup in its own file instead of `orrery.toml`, pass `--config <file>`
when starting `orrery-lighting` (or via `[agent.lighting]` `command`); see [Agents](agents.md).
