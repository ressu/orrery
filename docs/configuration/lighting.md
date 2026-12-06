# Lighting

Orrery's lighting agent (`orrery-lighting`) keeps lighting configuration separate from Klipper
while driving LED controllers over the local network. You define **controllers**, reusable
target-free **animations**, and sparse **scenes** that apply animations to segments on printer
state changes or macro calls.

## Quick start

```toml
[lighting.controller.case]
backend = "wled"
host = "192.168.1.50"
segments = { left = [0, 10], right = [10, 20] }

[lighting.animation.soft_breathe]
type = "breathe"
color = "#0066ff"
period = "3s"

[lighting.animation.bed_thermometer]
type = "thermometer"
heater = "heater_bed"
min_temp = 25.0
max_temp = 70.0
colors = ["#0066ff", "#ff2200"]

[lighting.scene.ready]
on = "ready"
transition = 2.0
brightness = 60
"case.left" = "soft_breathe"
"case.right" = "soft_breathe"

[lighting.scene.standby]
on = "standby"
transition = 3.0
"case.left" = { animation = "soft_breathe", brightness = 15 }
"case.right" = { animation = "soft_breathe", brightness = 15 }

[lighting.scene.heating]
on = "heating[heater_bed]"
"case.left" = "bed_thermometer"

[lighting.scene.printing]
on = "printing"
"case.left" = { type = "progress", colors = ["#0066ff", "#00cc66"] }

[lighting.scene.complete]
on = "complete"
duration = 120
next = "standby"
"case" = { type = "solid", color = "#00cc66", brightness = 40 }
```

---

## Controllers: `[lighting.controller.<name>]`

Each table defines one LED controller on the local network.

| Option | Default | What it does |
|---|---|---|
| `backend` | `"wled"` | Controller driver (`"wled"` for WLED over HTTP, or `"klipper"` for Klipper-attached LEDs via the Orrery Klipper plugin) |
| `host` | required (`wled`) | Controller IP address or hostname (optionally with `:port`, default port `80`; `.local` tries Avahi D-Bus then the system resolver) |
| `port` | `80` (`wled`) | Optional HTTP port override |
| `device` | required (`klipper`) | Klipper `printer.cfg` LED section name (for example `"neopixel LCD"` or `"led case"`); see [Klipper LEDs & plugin setup](#klipper-leds--plugin-setup) |
| `matrix` | none | Optional 2D WLED panel dimensions `[width, height]` (validated against WLED's configured 2D matrix) |
| `segments` | none | Named LED ranges: 1D `{ name = [start, stop] }` or 2D `{ name = [x0, y0, x1, y1] }` (half-open bounds). Regions on a controller may overlap across different scenes, but a single scene cannot bind overlapping targets |
| `preset_slot` | none | Optional WLED flash preset slot (`1`–`250`) to save `preset_scene` into (hash-checked to avoid flash wear) |
| `preset_scene` | none | Scene to save into `preset_slot` (required when `preset_slot` is set) |
| `preset_autoboot` | `true` | Automatically configure WLED's startup preset (`bootps`) to `preset_slot` when it differs |

---

## Animations: `[lighting.animation.<name>]`

Animations are target-free and reusable across controllers, segments, and scenes. Every animation
also accepts optional defaults that a scene or per-target binding can override:

| Option | Default | What it does |
|---|---|---|
| `type` | required | Animation type (see below) |
| `brightness` | `100` | Default segment brightness in percent (`0`–`100`) |
| `reverse` | `false` | Flip animation / bar fill direction |
| `transition` | `"500ms"` | Default transition duration (accepts `"500ms"`, `"2s"`, `"1m30s"`, or numeric seconds like `0.5`) |

### Visual guide to animation types

| Type | Controllers | Strip preview | Best used for |
|---|---|---|---|
| `solid` | `wled`, `klipper` | `[██████████]` steady single color | Work lights, `ready`, `complete` |
| `breathe` | `wled` | `[░░▒▒▓▓██▓▓▒▒░░]` smooth pulse | `standby`, `paused`, `ready` |
| `blink` | `wled`, `klipper` | `[██████████] ⇄ [░░░░░░░░░░]` crisp flash | `error`, filament runout, alerts |
| `chase` | `wled` | `[░░███░░░░░] → [░░░░░███░░]` moving pulse | `busy`, purging, loading |
| `scanner` | `wled` | `[░▒▓██▓▒░░░] ⇄ [░░░▒▓██▓▒░]` back-and-forth sweep | `homing`, `meshing`, `leveling` |
| `rainbow` | `wled` | `[R O Y G B I V]` cycling spectrum | Showcase, `complete` celebration |
| `thermometer` | `wled`, `klipper` | `[██████░░░░]` bar + cool→hot color shift | `heating` bed/extruder |
| `progress` | `wled`, `klipper` | `[████████░░]` live print completion bar | `printing` |
| `icon` | `wled` (2D) | 2D pixel-art icon or animated icon | Status indicators on 2D matrices |
| `text` | `wled` (2D) | Static or scrolling text / templates | Temps, progress %, ETA on 2D matrices |
| `bar_graph` | `wled` (2D) | Side-by-side vertical meter bars | Multi-heater + progress dashboard |
| `homing_axes` | `wled` (2D) | Per-axis `X Y Z` status indicator | `homing` on 2D matrices |
| `wled` | `wled` | Any stock WLED effect by name | Advanced custom looks |
| `wled_preset` | `wled` | Saved WLED preset slot (`1`–`250`) | Full-controller WLED presets |

### `solid`

| Option | Default | What it does |
|---|---|---|
| `color` | `"#ffffff"` | Hex color (`#RRGGBB` or `#RGB`) |

### `breathe`

| Option | Default | What it does |
|---|---|---|
| `color` / `colors` | `["#ffffff"]` | Single color or color stops to cycle through |
| `period` | `2.0` | Cycle duration in seconds (WLED clamps values above `10.0`s with a warning) |

### `blink`

| Option | Default | What it does |
|---|---|---|
| `color` | `"#ff2200"` | Active flash color |
| `background` | `"#000000"` | Off-phase color |
| `background_brightness` | `15` | Intensity of `background` (`0`–`100%` of segment `brightness`) |
| `period` | `2.0` | Blink cycle duration in seconds (WLED clamps values above `10.0`s with a warning) |
| `duty_cycle` | `50` | Percentage of each cycle spent on `color` (`0`–`100%`) |

### `chase`

| Option | Default | What it does |
|---|---|---|
| `color` | `"#0066ff"` | Pulse color |
| `background` | `"#000000"` | Background color for inactive LEDs |
| `background_brightness` | `15` | Intensity of `background` (`0`–`100%` of segment `brightness`) |
| `period` | `2.0` | Travel cycle duration in seconds (WLED clamps values above `10.0`s with a warning) |
| `width` | `30` | Pulse width (`0`–`100%`) |

### `scanner`

| Option | Default | What it does |
|---|---|---|
| `color` | `"#0066ff"` | Scanner color |
| `background` | `"#000000"` | Background color |
| `background_brightness` | `15` | Intensity of `background` (`0`–`100%` of segment `brightness`) |
| `period` | `2.0` | Sweep cycle duration in seconds (WLED clamps values above `10.0`s with a warning) |
| `trail` | `50` | Tail decay length (`0`–`100%`) |
| `dual` | `false` | Mirror two scanners from opposite ends |

### `rainbow`

| Option | Default | What it does |
|---|---|---|
| `period` | `2.0` | Cycle duration in seconds (WLED clamps values above `10.0`s with a warning) |
| `size` | `50` | Wavelength/spread (`0`–`100%`) |

### `thermometer`

| Option | Default | What it does |
|---|---|---|
| `heater` | required | Klipper heater or temperature sensor name (for example `"heater_bed"` or `"extruder"`) |
| `min_temp` | `25.0` | Temperature in °C corresponding to `0%` fill |
| `max_temp` | `70.0` | Temperature in °C corresponding to `100%` fill, or `"target"` to track the heater's active setpoint |
| `colors` | `["#0066ff", "#ff2200"]` | Cool → hot color stops (or `color = "#rrggbb"` for a single color) |
| `background` | `colors[0]` | Color for the unfilled portion of the strip (set `"#000000"` for off) |
| `background_brightness` | `15` | Intensity of the unfilled background (`0`–`100%` of segment `brightness`) |
| `orientation` | auto | Fill direction on 2D matrix segments: `"horizontal"` or `"vertical"` (defaults to horizontal when `width >= height`) |

Each new LED along the bar fades in smoothly as temperature rises. When Klipper is disconnected or
shut down (or when `max_temp = "target"` and the heater's target is `0`), the thermometer displays
`0%`.

### `progress`

| Option | Default | What it does |
|---|---|---|
| `colors` | `["#0066ff", "#00cc66"]` | Start → complete color stops (or `color = "#rrggbb"`) |
| `background` | `colors[0]` | Color for the unfilled portion of the strip (set `"#000000"` for off) |
| `background_brightness` | `15` | Intensity of the unfilled background (`0`–`100%` of segment `brightness`) |
| `orientation` | auto | Fill direction on 2D matrix segments: `"horizontal"` or `"vertical"` (defaults to horizontal when `width >= height`) |

### `icon` (2D matrix)

Displays a crisp pixel sprite centered in a 2D WLED segment. Set either `icon` or `sprite`.

| Option | Default | What it does |
|---|---|---|
| `icon` | none | Built-in `8×8` icon: `"flame"`, `"snowflake"`, `"check"`, `"pause"`, `"play"`, `"home"`, `"alert"` |
| `sprite` | none | Custom inline grid (`["..##..", ".####.", ...]`; `#` = `color`, `.` = `background`) |
| `color` | `"#ffffff"` | Foreground pixel color |
| `background` | `"#000000"` | Background pixel color |
| `background_brightness` | `15` | Intensity of the background (`0`–`100%` of segment `brightness`) |
| `period` | none | Optional blink cycle duration (for example `"1s"` on `alert`) |

### `text` (2D matrix)

Displays static or scrolling text on a 2D WLED segment. Supports `{progress}` (`0`–`100`),
`{print_state}`, `{time_remaining}` (such as `42m` or `1h23m`), `{eta}` (`HH:MM` local time),
`{elapsed}`, `{layer}`, `{total_layers}`, `{filename}`, `{<heater>.temp}`, and `{<heater>.target}`
template placeholders.

| Option | Default | What it does |
|---|---|---|
| `text` | required | Static string or template (for example `"{heater_bed.temp}/{heater_bed.target}"` or `"{progress}%"`) |
| `color` | `"#ffffff"` | Text color |
| `background` | `"#000000"` | Background color |
| `background_brightness` | `15` | Intensity of the background (`0`–`100%` of segment `brightness`) |
| `scroll` | `"auto"` | `"auto"` (scroll via WLED `"Scrolling Text"` when wider than segment, static `3×5` pixels when it fits), `true`, or `false` |
| `align` | `"center"` | `"left"`, `"center"`, or `"right"` for static rendering |
| `period` | `"3s"` | Scroll cycle duration when scrolling |

### `bar_graph` (2D matrix)

Renders multiple side-by-side vertical meters inside one 2D WLED segment.

| Option | Default | What it does |
|---|---|---|
| `bars` | required | List of sources: heater names (`"heater_bed"`, `"extruder"`) or `"progress"` |
| `colors` | `["#0066ff", "#ff2200"]` | Fill color stops |
| `background` | `colors[0]` | Unfilled background color |
| `background_brightness` | `15` | Intensity of the background (`0`–`100%` of segment `brightness`) |

### `homing_axes` (2D matrix)

Displays each axis letter (`X`, `Y`, `Z`, …) on a 2D WLED segment, blinking axes that are currently
homing and highlighting homed axes. Requires `klipper/orrery.py` for live homing state.

| Option | Default | What it does |
|---|---|---|
| `axes` | `"xyz"` | Axis letters to display (for example `"xyz"` or `"xyza"`) |
| `unhomed_color` | `"#222222"` | Color for axes that are not yet homed |
| `homing_color` | `"#00ccff"` | Blinking color for axes currently homing |
| `homed_color` | `"#00ff44"` | Color for homed axes |
| `background` | `"#000000"` | Background color |
| `period` | `"400ms"` | Blink cycle duration for axes currently homing |
| `underline` | `true` | Draw a 1-pixel underline beneath each homed axis |

### `wled` (advanced pass-through)

Run `orrery-lighting list-effects --host <ip>` to see the exact effect and palette names supported
by your controller.

| Option | Default | What it does |
|---|---|---|
| `effect` | required | Exact WLED effect name (for example `"Colorwaves"`, `"Candle"`) |
| `palette` | none | Optional WLED palette name (for example `"Lava"`, `"Ocean"`) |
| `colors` | `["#ffffff"]` | Up to 3 hex colors (`col[0..2]`) |
| `speed` | `50` | Effect speed (`0`–`100%`) |
| `intensity` | `50` | Effect intensity (`0`–`100%`) |

### `wled_preset`

Activates a saved preset slot (`1`–`250`) on a WLED controller. Because WLED presets replace the
entire controller state, `wled_preset` must target the whole controller (for example `"panel"`,
not `"panel.icon"`).

| Option | Default | What it does |
|---|---|---|
| `preset` | required | WLED preset slot (`1`–`250`) to activate |

---

## Scenes: `[lighting.scene.<name>]`

A scene applies animations sparsely to one or more targets (`"<controller>"` or
`"<controller>.<segment>"`). Targets **not** mentioned in a scene keep whatever was previously
applied to them.

- A scene cannot target both `"<controller>"` and `"<controller>.<segment>"` in the same table.
- Targeting `"<controller>"` expands to all defined `segments` on that controller.
- Each target value can be:
  - A reusable animation name: `"case.left" = "soft_breathe"`
  - A reference with per-target overrides: `"case.left" = { animation = "soft_breathe", brightness = 15 }`
  - An inline animation table: `"case.left" = { type = "solid", color = "#00cc66", brightness = 40 }`

Override precedence: **per-target override → scene setting → animation default → built-in default**.

### Scene options

| Option | Default | What it does |
|---|---|---|
| `on` | none | Explicit printer-state trigger name or list (see below) |
| `priority` | trigger default | Tie-breaker when multiple automatic triggers are active |
| `brightness` | none | Scene-wide brightness override (`0`–`100%`) |
| `transition` | none | Scene-wide fade-in duration (for example `"0s"` for `error`, `"2s"` for `ready`, or numeric seconds) |
| `through_blank` | `"auto"` | Fade to black and back in when switching scenes (`"auto"`, `true`, or `false`; see [Scene transitions on WLED](#scene-transitions-on-wled)) |
| `duration` | none | Auto-transition timer after entering this scene (for example `"30s"`, `"2m"`, or `120`) |
| `next` | automatic state | Scene to enter when `duration` expires |
| `cancel_on_change` | `true` | Cancel the pending timer if another scene is entered first |

### Scene transitions on WLED

`transition` sets the WLED crossfade duration. Changes to brightness, colors, and built-in effects
(`solid`, `breathe`, `blink`, `chase`, `scanner`, `rainbow`, `wled`, scrolling `text`) crossfade
smoothly on unchanged segment bounds.

When WLED doesn't support smooth direct transitions—such as changing segment layouts or updating
pixel-rendered animations (`thermometer`, `progress`, `icon`, static `text`, `bar_graph`)—`through_blank`
controls how the switch behaves:

- `"auto"` (default): Fades out to black and back in over `transition` when WLED doesn't support a
  smooth direct transition and `transition` is at least `500ms`. Shorter `transition` durations
  keep their exact timing without fading through black.
- `true`: Always fades out to black and back in, enforcing a minimum `transition` of `500ms`.
- `false`: Always switches directly without fading through black.

### Explicit printer-state triggers (`on`)

| Trigger name | Default priority | When it is active |
|---|---|---|
| `error` | `100` | Klippy shutdown/error (`webhooks.state` or `print_stats.state == "error"`) |
| `paused` | `80` | Print paused (`print_stats.state == "paused"` or `pause_resume.is_paused`) |
| `homing` | `70` | Printer homing rails (`orrery.homing` from optional `klipper/orrery.py`) |
| `heating` or `heating[<heater>]` | `60` | Any Klipper heater (or only `<heater>`, comma-separated for multiple) has `target > 0` and `temperature < target - 2.0` |
| `display_activity` | `55` | Debounced `[display]` encoder/button input (`orrery.display_activity` from optional `klipper/orrery.py`) |
| `printing` | `50` | Print in progress (`print_stats.state == "printing"`) |
| `complete` (alias `done`) | `40` | Print finished (`print_stats.state == "complete"`) |
| `cancelled` | `40` | Print cancelled (`print_stats.state == "cancelled"`) |
| `busy` | `30` | Printer moving/executing (`idle_timeout.state == "Printing"`) |
| `ready` (alias `idle`) | `10` | Klippy ready (`idle_timeout.state == "Ready"`) |
| `standby` | `5` | Klippy idle timeout reached (`idle_timeout.state == "Idle"`) |
| `disconnected` | `0` | Klippy disconnected |

---

## Klipper macros & Orrery actions

`orrery-lighting` registers two Klipper remote methods (`lighting_scene` and
`lighting_cancel_timer`) and agent methods `set_scene`, `cancel_timer`, and `GET /agent/lighting/status`.

### Calling from Klipper macros

A single `LED_SCENE` macro lets your `PRINT_START`, `G28`, or `BED_MESH_CALIBRATE` macros trigger
any scene:

```ini
[gcode_macro LED_SCENE]
gcode:
    {% set scene = params.SCENE|default("") %}
    {% if scene %}
        {action_call_remote_method("lighting_scene", scene=scene)}
    {% endif %}
```

### Calling from Orrery buttons/actions

```toml
[agent.lighting.action.worklight]
method = "set_scene"
params = { scene = "worklight" }
```

---

## Previewing scenes & animations from the CLI

```bash
# Preview a full scene (sweeps any thermometer/progress bars 0% -> 100% over 5s)
orrery-lighting preview --config leds.toml --scene heating

# Preview a reusable animation directly on a controller or segment
orrery-lighting preview --config leds.toml --animation bed_thermometer --controller case.left --percent 65

# List the exact WLED effect and palette names on a controller (for type = "wled")
orrery-lighting list-effects --host 192.168.1.50
```

---

## How it runs

Lighting runs in a separate program, `orrery-lighting`, in the same folder as Orrery. Orrery starts
it automatically when any `[lighting.*]` table is configured in `orrery.toml`.

To keep a large lighting setup in its own file instead of `orrery.toml`, pass `--config <file>`
when starting `orrery-lighting` (or via `[agent.lighting]` `command`); see [Agents](agents.md).

You can also pass a WebSocket URL (`ws://...` or `wss://...`) as the socket argument to run
`orrery-lighting` standalone or from another machine:

```bash
orrery-lighting --config leds.toml ws://printer.local:7125/websocket
```

When connected over WebSocket, `--config <file>` is required if the server does not host
`[lighting.*]` sections, and Orrery-specific HTTP endpoints (`/agent/lighting/*`) are skipped while
Klipper remote methods (`lighting_scene`, `lighting_cancel_timer`) and status subscriptions work
normally. Remote WebSocket connections currently rely on network trust (API-key authentication for
remote agents is planned).

### Klipper LEDs & plugin setup

Controllers with `backend = "klipper"` (and the `homing` / `display_activity` triggers) use the
Orrery Klipper plugin (`klipper/orrery.py`). When any `[lighting.*]` section is configured (or
`[setup] klipper_plugin = true`), `sudo ~/orrery/orrery setup` links `klipper/orrery.py` into
`~/klipper/klippy/extras/orrery.py`; add `[orrery]` to `printer.cfg` (above `SAVE_CONFIG`) to
enable it.
