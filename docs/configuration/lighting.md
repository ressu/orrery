# Lighting

Orrery's lighting agent (`orrery-lighting`) keeps lighting configuration separate from Klipper
while driving LED controllers over the local network.

```toml
[lighting.controller.case]
backend = "wled"
host = "192.168.1.50"
segments = { bed = [0, 10], hotend = [10, 20] }

[lighting.animation.bed_thermometer]
target = "case.bed"
type = "thermometer"
heater = "heater_bed"
min_temp = 25.0
max_temp = 70.0
colors = ["#0066ff", "#ff2200"]
background = "#000000"
brightness = 50
transition = 0.5
```

## Controllers: `[lighting.controller.<name>]`

Each table defines one LED controller on the local network.

| Option | Default | What it does |
|---|---|---|
| `backend` | `"wled"` | Controller driver (`"wled"`, targeting stock WLED 0.15.x) |
| `host` | required | Controller IP address (optional `:port`, default port `80`). Stage 1 supports IP addresses only |
| `port` | `80` | Optional HTTP port override |
| `segments` | none | Named LED ranges `{ name = [start, stop] }` (half-open `[start, stop)`) |

Stage 1 deploys segment and animation state live to WLED's RAM (`POST /json/state`) on connect and
reconnect, without saving presets to flash.

## Animations: `[lighting.animation.<name>]`

### Thermometer (`type = "thermometer"`)

Fills a strip or segment proportionally to a Klipper heater or temperature sensor.

| Option | Default | What it does |
|---|---|---|
| `target` | required | `"<controller>"` (entire strip) or `"<controller>.<segment>"` |
| `type` | required | `"thermometer"` |
| `heater` | required | Klipper heater or temperature sensor name (for example `"heater_bed"` or `"extruder"`) |
| `min_temp` | `25.0` | Temperature in °C corresponding to `0%` fill |
| `max_temp` | `70.0` | Temperature in °C corresponding to `100%` fill, or `"target"` to track the heater's active setpoint |
| `colors` | `["#0066ff", "#ff2200"]` | One or more `#RRGGBB` / `#RGB` color stops interpolated from cool to hot (or `color = "#rrggbb"` for a single color) |
| `background` | `"#000000"` | Color for the unfilled portion of the strip |
| `brightness` | `100` | Segment brightness in percent (`0`–`100`) |
| `reverse` | `false` | Flip the bar fill direction |
| `transition` | `0.5` | Transition time in seconds |

When Klipper is disconnected or shut down (or when `max_temp = "target"` and the heater's target is
`0`), the thermometer displays `0%`.

## How it runs

Lighting runs in a separate program, `orrery-lighting`, in the same folder as Orrery. Orrery starts
it automatically when any `[lighting.*]` table is configured in `orrery.toml`.

To keep a large lighting setup in its own file instead of `orrery.toml`, pass `--config <file>`
when starting `orrery-lighting` (or via `[agent.lighting]` `command`); see [Agents](agents.md).
