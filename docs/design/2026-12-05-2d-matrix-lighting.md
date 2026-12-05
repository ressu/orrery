# 2D Matrix Animations for `orrery-lighting`

**Status (2026-12-05):** Design — extends [2026-11-22-led-controllers.md](2026-11-22-led-controllers.md)
for 2D LED panels such as `8×32`, `8×8`, and `16×16` WLED matrices.

## Why 2D matrices

A 1D strip shows color and fill level. A small 2D matrix (such as an `8×32` WS2812 panel) turns
printer status into something immediately readable across the room: a flame icon next to
`"BED 60/60"`, a live `"42%"` readout next to a print icon, or a side-by-side bed/hotend/progress
bar graph—all driven from sparse scenes in `orrery.toml` with zero custom firmware.

## Design choices

1. **Rely on WLED's 2D Matrix configuration (`leds.matrix` + `startY`/`stopY`)**:
   When WLED is set to **2D Matrix** in **Config → 2D Configuration** (`width × height`,
   serpentine wiring, and origin corner), WLED handles `(x, y) → LED index` mapping in firmware
   and supports independent rectangular segments using `start`, `stop`, `startY`, and `stopY`.
2. **Keep `POST /json/state` (`fx` + `seg[].i`), skip UDP/DDP**:
   - WLED's UDP live modes (DDP, E1.31, Art-Net) take over the **entire** controller and suspend
     WLED's own segment effects.
   - Using `POST /json/state` lets scenes mix **custom pixel frames** (`seg[].i`, run-length
     encoded) on one region with **native WLED 2D effects** (such as `Scrolling Text` or
     `Fire 2012`) on another region of the same `8×32` panel.
   - For 256 LEDs (`8×32`), a run-length encoded icon or static text frame is ~0.5–1.5 KB of JSON
     and only sent on change (or at most 2 Hz for live meters/text).

---

## Controller and segment geometry

A 2D controller declares `matrix = [width, height]` and rectangular `segments = { name = [x0, y0, x1, y1] }`
(half-open `[x0, x1) × [y0, y1)`):

```toml
[lighting.controller.panel]
host = "wled-panel.local"
matrix = [32, 8]
segments = { icon = [0, 0, 8, 8], info = [8, 0, 32, 8] }
```

- **Validation on connect**: `GET /json/info` reports `leds.matrix = { w, h }` when WLED 2D mode
  is enabled. `orrery-lighting` warns if `leds.matrix` is missing or smaller than `matrix`, and
  clamps/skips out-of-bounds segments just like 1D strips.
- **No mixing 1D and 2D segments**: All `segments` on a `matrix` controller use 4-element
  `[x0, y0, x1, y1]` bounds; 1D controllers keep 2-element `[start, stop]` bounds.
- **1D strips inside a 2D panel**: A rectangle with `height == 1` or `width == 1` (such as
  `bar = [0, 7, 32, 8]`) naturally acts as a 1D strip for `progress` or `thermometer`.
- **Overlapping named regions across scenes**: A controller may define overlapping named
  regions (for example `q1 = [0, 0, 8, 8]`, `q2 = [8, 0, 16, 8]`, and `left_half = [0, 0, 16, 8]`).
  A single scene cannot target two overlapping regions, and activating a region evicts any
  previously active targets on that controller whose rectangle intersects it.
- **Whole-controller targets**: Targeting `"panel"` expands to all defined 2D `segments` (or
  `[0, 0, width, height]` if none are defined).
- **WLED payload**: Each 2D segment deploys with `"start": x0, "stop": x1, "startY": y0, "stopY": y1`.
- **Transitions on WLED**: `transition` (`tt`) crossfades brightness, colors, and built-in WLED
  effects (`fx`) on unchanged segment bounds, while segment layout changes and `seg[].i` pixel
  frames snap directly in stock WLED. Routing through a brief dim/blank scene (`duration` + `next`)
  avoids jarring layout snaps without needing a custom WLED usermod.

---

## Animation behavior on 2D regions

### Existing animations
- **`solid`, `breathe`, `blink`, `chase`, `scanner`, `rainbow`, `wled`**: Work unchanged on 2D
  WLED segments (`fx` + `startY`/`stopY`).
- **`thermometer` and `progress`**: Add optional `orientation = "horizontal" | "vertical"`
  (defaulting to `"horizontal"` when `width >= height`, `"vertical"` otherwise), rendering full
  columns or rows with smooth leading-edge interpolation via `seg[].i`.

### New 2D animation types

#### 1. `icon`
Displays a crisp pixel sprite centered in the target region, rendered via run-length `seg[].i`.

| Option | Default | What it does |
|---|---|---|
| `icon` | none | Built-in icon name: `"flame"`, `"snowflake"`, `"check"`, `"pause"`, `"play"`, `"home"`, `"alert"` |
| `sprite` | none | Custom inline grid (`["..##..", ".####.", ...]`; `#` = `color`, `.` = `background`) |
| `color` | `"#ffffff"` | Foreground pixel color |
| `background` | `"#000000"` | Background pixel color |
| `background_brightness` | `15` | Background intensity (`0`–`100%`) |
| `period` | none | Optional blink/pulse cycle duration (for example `"1s"` on `alert`) |

#### 2. `text`
Displays short live printer text with simple template placeholders:
`{progress}` (`0`–`100`), `{print_state}`, `{heater_bed.temp}`, `{heater_bed.target}`,
`{extruder.temp}`, `{extruder.target}`.

| Option | Default | What it does |
|---|---|---|
| `text` | required | Static string or template (for example `"{heater_bed.temp}/{heater_bed.target}"` or `"{progress}%"`) |
| `color` | `"#ffffff"` | Text color |
| `background` | `"#000000"` | Background color |
| `background_brightness` | `15` | Background intensity (`0`–`100%`) |
| `scroll` | `"auto"` | `"auto"` (scroll via WLED `"Scrolling Text"` `fx` when wider than region, static `seg[].i` when it fits), `true`, or `false` |
| `align` | `"center"` | `"left"`, `"center"`, or `"right"` for static rendering |
| `period` | `"3s"` | Scroll cycle duration when scrolling |

#### 3. `bar_graph`
Renders multiple side-by-side meters inside one 2D region (for example bed, extruder, and print
progress columns), using `seg[].i` run-length encoding.

| Option | Default | What it does |
|---|---|---|
| `bars` | required | List of sources: heater names (`"heater_bed"`, `"extruder"`) or `"progress"` |
| `colors` | `["#0066ff", "#ff2200"]` | Fill color stops |
| `background` | `colors[0]` | Unfilled background color |
| `background_brightness` | `15` | Background intensity (`0`–`100%`) |

---

## Example `8×32` showcase configuration

```toml
[lighting.controller.panel]
host = "wled-panel.local"
matrix = [32, 8]
segments = { icon = [0, 0, 8, 8], info = [8, 0, 32, 8] }

[lighting.scene.standby]
on = "standby"
brightness = 20
"panel.icon" = { type = "icon", icon = "snowflake", color = "#4488ff" }
"panel.info" = { type = "text", text = "IDLE", color = "#4488ff" }

[lighting.scene.heating]
on = "heating[heater_bed]"
brightness = 45
"panel.icon" = { type = "icon", icon = "flame", color = "#ff4400" }
"panel.info" = { type = "text", text = "{heater_bed.temp}/{heater_bed.target}", color = "#ffaa00" }

[lighting.scene.printing]
on = "printing"
brightness = 45
"panel.icon" = { type = "icon", icon = "play", color = "#00cc66" }
"panel.info" = { type = "text", text = "{progress}%", color = "#ffffff" }

[lighting.scene.complete]
on = "complete"
duration = "2m"
next = "standby"
"panel.icon" = { type = "icon", icon = "check", color = "#00cc66" }
"panel.info" = { type = "text", text = "DONE", color = "#00cc66" }

[lighting.scene.error]
on = "error"
"panel.icon" = { type = "icon", icon = "alert", color = "#ff0000", period = "1s" }
"panel.info" = { type = "text", text = "ERROR", color = "#ff0000" }
```

---

## Implementation phases

1. **Phase 1 — 2D geometry & WLED deployment**:
   `matrix = [w, h]`, `[x0, y0, x1, y1]` segment bounds, `leds.matrix` validation, `startY`/`stopY`
   in `build_deploy_state`, and 2D `thermometer`/`progress` orientation.
2. **Phase 2 — `icon` animation & run-length `seg[].i` encoder**:
   Built-in `8×8` icon table, inline `sprite` parser, and generic 2D pixel-buffer → `[start, stop, rgb]`
   run-length encoder.
3. **Phase 3 — `text` & `bar_graph`**:
   Compact `3×5` / `5×7` bitmap font, template interpolation, hybrid `"Scrolling Text"` vs static
   `seg[].i`, and multi-column `bar_graph`.
