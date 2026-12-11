# Presets

Presets are boolean switches in `[presets]` that turn bundled processors and update-manager entries on or off. Format and metadata presets start on by default, and optional tools like `klipper_estimator` start off.

```toml
[presets]
klipper_estimator = true
```

## Options

These go in `[presets]` in `orrery.toml`:

| Option | Default | What it does |
|---|---|---|
| `ufp` | `true` | Unpacks Cura `.ufp` print files |
| `gcode_3mf` | `true` | Unpacks OrcaSlicer and BambuStudio `.gcode.3mf` print files |
| `bgcode` | `true` | Unpacks PrusaSlicer binary `.bgcode` print files |
| `gcode_metadata` | `true` | Reads slicer metadata and thumbnails from G-code |
| `klipper_estimator` | `false` | Runs `klipper_estimator` on G-code and lists it in the update manager |

Unknown names or non-boolean values in `[presets]` stop Orrery at startup with an error.

## Overriding a preset

You can override any option of an active preset in its own `[processor.<name>]` or `[update_manager.<name>]` table. To turn off only one part of a preset, set `enabled = false` in that table instead of disabling the whole preset.

For example, this enables `klipper_estimator` only as a processor and leaves it out of the update manager:

```toml
[presets]
klipper_estimator = true

[update_manager.klipper_estimator]
enabled = false
```

## Generated settings

Each active preset generates the settings below.

### `ufp`

Runs Orrery's built-in UFP reader:

```toml
[processor.ufp]
extension = ".ufp"
priority = -100
postprocess = "always"
timeout = 300
enabled = true
```

### `gcode_3mf`

Runs Orrery's built-in sliced 3MF reader:

```toml
[processor.gcode_3mf]
extension = ".gcode.3mf"
priority = -100
postprocess = "always"
timeout = 300
enabled = true
```

### `bgcode`

Runs Orrery's built-in binary G-code reader:

```toml
[processor.bgcode]
extension = ".bgcode"
priority = -100
postprocess = "always"
timeout = 300
enabled = true
```

### `gcode_metadata`

Runs Orrery's built-in G-code metadata and thumbnail reader:

```toml
[processor.gcode_metadata]
extension = ".gcode"
priority = -50
postprocess = "always"
timeout = 300
enabled = true
```

### `klipper_estimator`

Runs `orrery-processor-estimator` and adds `klipper_estimator` to [The update manager](update-manager.md) when the update manager is enabled:

```toml
[processor.klipper_estimator]
command = ["orrery-processor-estimator"]
priority = 0
postprocess = "always"
timeout = 600
enabled = true

[update_manager.klipper_estimator]
type = "executable"
repo = "Annex-Engineering/klipper_estimator"
path = "~/printer_data/tools/klipper_estimator"
is_system_service = false
install = true
```

Orrery also sets `asset` to match your system (`klipper_estimator_rpi` on ARM Linux, `klipper_estimator_linux` on x86_64 Linux, or `klipper_estimator_osx` on macOS). When Klipper connects, Orrery writes `klipper_estimator`'s config file automatically.

If you use `[analysis]` in `moonraker.conf`, Orrery turns on the `klipper_estimator` preset and applies your `[analysis]` settings on top; see [Moonraker compatibility](moonraker-compat.md).
