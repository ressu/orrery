# LED controllers

**Status (2026-12-04):** Stage 1 and Stage 2 are under active development (`orrery-lighting` + stock
WLED 0.15.1): reusable target-free animations (`solid`, `breathe`, `blink`, `chase`, `scanner`,
`rainbow`, `thermometer`, `progress`, plus `wled` pass-through), sparse `[lighting.scene.*]`
snapshots with explicit `on` printer-state triggers, scene-level `transition` / `brightness`,
auto-transition timers (`duration` + `next`), `lighting_scene` remote method for a single
`LED_SCENE` macro, and `preview` / `list-effects` CLI subcommands. Persistent preset saving,
serial/CAN transports, and the usermod remain for later stages.

orrery gets a lighting agent, `orrery-lighting`, that drives LED controllers (starting with WLED).
Lighting stays clearly separate from printer configuration while still living in orrery's config:
the controllers, their segments, the animations, and later which printer states play them. When a
controller connects, the agent deploys the configuration to it. The controller runs the animation
itself, so neither orrery nor Klipper does any work per frame.

## Why

Today an LED setup on a Klipper printer takes one of two routes, and both hurt:

- **Moonraker's `[wled]`** can trigger presets, but the setup is spread over four places. You
  build and flash WLED, join it to the network, make the presets in WLED's own UI, add it to
  `moonraker.conf`, and then write the macros that call it. It works well for simple things,
  such as "chamber light on" or "blink red when the filament runs out", but you lose more than
  you need to.
- **led_effect** keeps everything in Klipper's config and reacts to the print as it runs, such
  as Pink-0's gradients that follow the bed and hotend temperatures. But Klipper renders every
  frame, at 24 frames a second, and sends it to the LEDs.

This design keeps led_effect's "one place to configure it" and its reaction to the printer's
state, and lets WLED do the animation it's already good at.

## What it isn't

**It isn't a replacement for led_effect** (user, 2026-11-22). It's a new feature that works the
way we want it to. So there's no importer for `[led_effect]` sections, and the config doesn't
copy led_effect's layer syntax. Importing would only tie the design to led_effect's model.

**What we give up:** effects that follow fast events. led_effect's `homing` layer reacts to
endstops from inside Klipper's homing code. The agent only sees `toolhead.homed_axes` change in
status updates, about 250 ms later. That's enough to flash once per axis, but it can't follow
the endstop as it triggers. The user accepts this.

## The pieces

| Piece | Where it runs | What it does |
|---|---|---|
| `orrery-lighting` | The printer's host, as an agent (`lighting`) | Reads the config, follows the printer's state, deploys to controllers, and updates live inputs |
| WLED (stock in Stage 1, optional usermod later) | Each LED controller | Plays effects locally; later takes setup and commands over serial or CAN, and reports a setup hash |
| The lighting config | `[lighting.*]` in `orrery.toml` (or `--config`) | Human-readable lighting setup in one place, without WLED-specific terminology |

A **usermod** is WLED's way to add features: C++ code built into the firmware, without forking
WLED.

The agent works like the Spoolman agent: it subscribes to the printer objects it needs, and
registers a remote method so that macros can call it. orrery starts it with `command`, as it
starts `orrery-spoolman` (see `2026-11-15-plugin-interface.md`).

## Connecting a controller

A controller connects in one of three ways, chosen per controller. The agent sends the same
messages over each one.

- **IP:** WLED's JSON API, over HTTP or its websocket. This works with stock WLED, but it puts
  one more device on WiFi, and the user doesn't want to depend on WiFi on the printer.
- **Serial:** a USB cable, or a UART on the host's pins. Stock WLED already takes JSON state
  over serial at 115200 baud; Moonraker's `StripSerial` uses it.
- **CAN:** a bus that several controllers share. It needs the fewest parts, but the ESP32
  boards people have rarely have a CAN transceiver.

The first target is the boards people already own, so serial and IP come first. New boards
built for this are out of scope for this note.

## Setting up a controller from the config

The agent sets up a controller so that plugging in a new one is the only step. It works like
`orrery import`: run it any number of times, and the result is the same.

1. The controller connects, and reports a hash of the setup it holds.
2. The agent compares it with the hash of the config.
3. If they differ, the agent sends the setup: the LED count and color order, the segments, and
   the effects. Then the controller saves it and reports the new hash.

What stock WLED allows decides where the usermod is needed:

- **Over IP,** WLED's HTTP API can already write its settings (`/json/cfg`) and presets. This
  is still to check.
- **Over serial,** stock WLED takes only state: the effect, colors, speed, and so on. Writing
  settings and saving the setup needs the usermod.

**First boot.** WLED opens its own WiFi access point when it has no network to join. For a
controller on serial or CAN, the setup turns that access point off, or the config says to keep
it for debugging.

## Effects

Effects are WLED's own effects: breathe, gradient, chase, strobe, percent, and the rest. Where
none fits, the usermod adds a custom effect. Blending several layers, as led_effect does, isn't
a goal; it's one effect that we can build if we need it (user, 2026-11-22).

**Inputs.** Some effects follow a value from the printer, such as a heater's temperature
against its target, or the print's progress. The agent sends the value when it changes, at
most about twice a second, and the controller animates in between. These values change slowly,
so the effect should look the same as one Klipper renders.

**When the host stops.** The agent sends a heartbeat. If the controller stops hearing it, it
plays the config's "host lost" effect by itself. led_effect can't do this, because it stops
when Klipper stops.

## States

The config maps printer states to effects, so most of today's LED macros aren't needed.
Pink-0 has 16 `status_*` macros, and each one stops every effect and starts a list of new ones.
That's a table, and it belongs in the config.

- **States the agent can see** come from Klipper's status: idle, heating, printing, paused,
  done, and error.
- **States only a macro knows,** such as meshing or cleaning, come from one macro, `LED_STATE
  STATE=<name>`, which calls the agent's remote method. The agent publishes this macro, so
  nobody writes it by hand (see [Publishing the macros](#publishing-the-macros)).
- **Each state has a priority.** The highest active state plays. When a filament runout clears,
  the LEDs go back to the printing effect, with no macro having to remember it.

## Publishing the macros

The agent writes its macros into a file in the `config` root, through orrery's file upload
code (user, 2026-11-22). That's the code `server.files.upload` uses, so the file gets the same
checks, and Fluidd hears about it with `notify_filelist_changed`. Klipper and Kalico both read
it with one line in `printer.cfg`, such as `[include agents/wled/macros.cfg]`.

- **A new agent method** writes the file, because agents talk over the socket, not HTTP
  uploads. An agent may write only inside its own folder, such as `agents/wled/`, so it can't
  change the rest of the printer's config.
- **The agent writes only when the content changes,** so an unchanged file doesn't wear the SD
  card or announce a change.
- **Klipper loads macros when it restarts.** The agent never restarts Klipper, since a print
  might be running. It adds a warning that Klipper needs a restart, and Fluidd shows it.

## The config

**The lighting config goes under `[lighting.*]` in `orrery.toml`** by default (user, 2026-12-03).
The agent never reads `orrery.toml` directly: it asks orrery for its config through
`orrery.agent.config`, so it works the same when it runs on another machine.

- **Human-readable naming:** User-facing config avoids WLED-specific names and raw wire units
  (`0..=255`, deciseconds, effect IDs) in favor of clear concepts (`[lighting.controller.<name>]`,
  `[lighting.animation.<name>]`, `type = "thermometer"`, `brightness` in `0..=100%`, `transition`
  in seconds). WLED is kept strictly as a controller backend (`backend = "wled"`).
- **Distinct from `moonraker.conf`:** `orrery.toml` and `moonraker.conf` are two distinct
  configurations; lighting lives only in `orrery.toml` (or `--config`), with no shared namespace
  with Moonraker's `[wled]` sections.
- **Built-in agent:** When any `[lighting]` or `[lighting.*]` section is present, orrery starts
  `orrery-lighting` from its own folder as the `lighting` agent, overridable via `[agent.lighting]`.

**A separate file for big setups** is the agent's own flag, `--config <file>`, not an option in
`orrery.toml` (user, 2026-11-22). The file is where the agent runs, and `orrery.toml` shouldn't
need to know about the agent's machine. With the flag, the agent reads its settings from that
file and doesn't ask orrery. A relative path is relative to the agent's working folder.

```
orrery-lighting --config ~/printer_data/config/leds.toml
```

### Scene-based configuration shape

`[lighting.animation.*]` defines reusable, target-free animations, and `[lighting.scene.*]`
applies them sparsely to targets (`"<controller>"` or `"<controller>.<segment>"`) with optional
scene-wide or per-target overrides (`brightness`, `transition`), explicit printer-state triggers
(`on`), and auto-transition timers (`duration` + `next`):

```toml
[lighting.controller.case]
backend = "wled"                    # default "wled"
host = "192.168.1.50"               # IP address only
segments = { left = [0, 10], right = [10, 20] }

[lighting.animation.soft_breathe]
type = "breathe"
color = "#0066ff"
speed = 35

[lighting.animation.bed_thermometer]
type = "thermometer"
heater = "heater_bed"               # any Klipper heater or temperature sensor
min_temp = 25.0                     # °C (default: 25.0)
max_temp = 70.0                     # °C (default: 70.0, or "target")
colors = ["#0066ff", "#ff2200"]     # cool -> hot color stops (or single color)
background_brightness = 15          # % intensity of unfilled background LEDs

[lighting.scene.ready]
on = "ready"                        # explicit printer-state trigger
transition = 2.0                    # fade-in seconds when entering this scene
brightness = 60                     # scene-wide default brightness (0-100%)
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

[lighting.scene.complete]
on = "complete"
duration = 120                      # auto-transition after 2 minutes
next = "standby"
"case" = { type = "solid", color = "#00cc66", brightness = 40 }
```

- **Default `max_temp = 70.0` °C** (user, 2026-12-03): hot enough to cause burns on prolonged touch,
  so the bar stays meaningful during cooldown and on passive sensors. Users can override it with
  another fixed temperature or `"target"` to track the heater's active setpoint.
- **Disconnected / shutdown state:** displays `0%` fill in Stage 1. This will be revisited later
  with safety in mind (for example, keeping a residual-heat or fault indication when Klipper drops).
- **Dynamic effect resolution:** The WLED backend asks each controller for `/json/eff` and resolves
  effect names (such as `"Percent"` for `thermometer`) to IDs at runtime rather than hardcoding
  numbers. It assumes latest stock WLED (0.15.x).
- **Live RAM deployment only:** Stage 1 never writes presets (`psave`) or `/json/cfg` to flash.
  Saving presets must be a deliberate feature in a later stage so flash wear stays under control.
- **Dual-path bar rendering (`seg[].i` + future usermod):** On stock WLED, `thermometer` and
  `progress` render via `seg[].i` range triples (avoiding `Percent`'s reset flicker while keeping
  payloads O(1) in strip length). When the future Stage 4 usermod is present on a controller,
  `orrery-lighting` can detect its custom bar effect via `/json/eff` and delegate smooth 40+ fps
  interpolation to the controller MCU while keeping `seg[].i` for unmodified WLED devices.

## The order of work

1. **Stage 1 — `orrery-lighting` with stock WLED over IP (RAM-only, thermometer):** `[lighting.*]`
   config (plus `--config`), IP-only HTTP JSON deployment (`POST /json/state`), and the
   heater-temperature `thermometer` animation (rendered via `seg[].i` range triples for
   flicker-free updates). Complete and verified on hardware.
2. **Stage 2 — Curated animations, sparse scenes, remote methods, and CLI preview:** Complete and
   verified on hardware.
   - Curated human-readable animation types (`solid`, `breathe`, `blink`, `chase`, `scanner`,
     `rainbow`, `thermometer`, `progress`) plus an explicit `wled` effect pass-through.
   - Reusable `[lighting.animation.*]` definitions and sparse `[lighting.scene.*]` tables with
     per-target / scene overrides, `duration` + `next` auto-transition timers, and explicit
     `on` triggers (`error`, `paused`, `heating` / `heating[<heater>]`, `printing`, `complete`,
     `cancelled`, `busy`, `ready`, `standby`, `disconnected`).
   - Klippy remote methods (`lighting_scene`, `lighting_cancel_timer`) and agent RPC/HTTP
     methods (`set_scene`, `cancel_timer`, `status`).
   - `orrery-lighting preview` and `list-effects` CLI subcommands, plus `ws://`/`wss://` WebSocket
     transport in `orrery-agent` for standalone or remote connections.
3. **Stage 3 — Deliberate preset saving and hostname / `.local` mDNS resolution:** Complete.
   - Opt-in, hash-checked WLED preset persistence (`preset_slot`, `preset_scene`,
     `preset_autoboot`) via `psave` and `/presets.json` + `/json/cfg` (`bootps`).
   - `.local` mDNS resolution via Avahi D-Bus (with system-resolver fallback) and general
     hostname support.
   - Macro publishing dropped from Stage 3 since a single `LED_SCENE` macro suffices.
4. **Stage 4 — Serial transport, usermod, CAN, and flashing:**
   - Serial and CAN transports, WLED usermod for setup-hash sync / heartbeat / "host lost"
     fallback, and first-time flashing via `espflash`.

## Left for later

- **API-key auth for remote WebSocket agents:** allow `orrery-agent` (and `orrery-lighting`) to
  authenticate with an API key when connecting over `ws://`/`wss://` to a remote Orrery instance
  outside trusted local networks.
- **Klipper-provided lights & display blanking:** future design item (user, 2026-12-04) to cover
  Klipper-attached LEDs/neopixels (such as BlueV2's `LCD` neopixel controlling screen backlight
  and dial LED) so idle/standby scenes can dim displays and wake on dial touch or print start
  without spamming Klipper's G-code console.
- **Optional Klipper plugin for explicit triggers:** open todo (user, 2026-12-04) to add an
  optional Klipper extras module that exports explicit printer events/triggers (such as homing,
  bed meshing, QGL, Z-tilt, or filament runout) directly back to Orrery without requiring manual
  G-code macro wrappers.
- **Display grids (2D LED matrices):** open question (user, 2026-12-03) whether to support 2D LED
  grids/matrices in the future (e.g., WLED's 2D matrix layouts, icons, text, or 2D meters) and how
  that would extend controller geometry and target definitions beyond 1D `[start, stop)` segments.
- **Safety on disconnect:** revisit what a thermometer or status animation should show when Klippy
  disconnects or shuts down (Stage 1 defaults to `0%`).
- **Deliberate preset saving & flash wear:** saving compiled presets to controller flash must be an
  explicit, deliberate mechanism (change-hashed / opt-in) rather than writing on every state update.
- **Moonraker's `[wled]` and `machine.wled.*`:** left open (user, 2026-11-22). They might come
  later as part of `[moonraker_compat]`, but this design puts no effort into them.
- **Messages on the wire:** designed with the final design (user, 2026-11-22). CAN frames hold
  8 bytes, so CAN needs a compact encoding, and serial might share it.
- **Config changes while the agent runs:** whether orrery tells the agent that its config
  changed, or the agent restarts.
