# Processors

A processor runs on G-code files after upload, before a print starts, or both. It can rewrite the
G-code (such as updating `M73` progress lines with `klipper_estimator`) and update file metadata
(such as `estimated_time`), while keeping your original upload untouched.

## Configuring `[processor.<name>]`

Each `[processor.<name>]` table in `orrery.toml` configures one processor:

| Option | Default | What it does |
|---|---|---|
| `command` | required | Program and initial arguments to run |
| `postprocess` | `"upload"` | When the processor runs: `upload`, `print`, `always`, or `manual` |
| `priority` | `0` | Order when chaining processors; lower numbers run first |
| `timeout` | `300` | Seconds before Orrery aborts the processor |
| `enabled` | `true` | `false` disables the processor |

### When processors run (`postprocess`)

- **`upload`**: Runs in the background after a file is uploaded or found on disk.
- **`print`**: Runs right before a print starts if the file hasn't been processed by this processor
  yet or its cached output isn't found.
- **`always`**: Runs in the background on upload, and also before a print starts for any file that
  wasn't processed yet or whose cached output isn't found (including files uploaded before you
  enabled the processor).
- **`manual`** (or **`never`**): Never runs automatically.

Background processing waits while a print is active, and only one reader or processor runs at a
time at low CPU and disk priority so prints aren't slowed down.

### Chaining readers and processors

If a file uses a [reader](readers.md) (`.ufp`, `.gcode.3mf`, or `.bgcode`), the reader extracts the
G-code first. Enabled processors then run in `priority` order (alphabetical by name on ties). Each
processor receives the latest G-code output from the previous step, and any G-code or metadata it
produces replaces the previous step's output for printing and downloading.

## Writing a custom processor

Orrery runs `command` with two extra arguments: the input G-code path and a work folder. The
program writes any output files into the work folder and prints one JSON object to standard output:

```json
{
  "version": 1,
  "gcode": "model.gcode",
  "metadata": {"estimated_time": 930}
}
```

- `gcode` is optional: the processed G-code file in the work folder for Klipper to print.
- `metadata` is optional: fields from `server.files.metadata` to update or override.

The program exits with `0` on success and must not modify the input file.

## Examples

### `klipper_estimator`

Orrery includes `orrery-processor-estimator` to run `klipper_estimator` as a processor:

```toml
[processor.klipper_estimator]
command = ["orrery-processor-estimator"]
postprocess = "always"
```

When Klipper connects, Orrery writes a `klipper_estimator` config file automatically. You can also
pass `--config-file <path>` or `--platform <rpi|linux|osx|auto>` in `command`.

If you enable [The update manager](update-manager.md), Orrery lists `klipper_estimator` there
automatically so you can install and update it from Fluidd or Mainsail. If you already use
`[analysis]` in `moonraker.conf`, see [Moonraker compatibility](moonraker-compat.md).
