# Processors

A processor converts non-G-code formats into G-code, transforms G-code (such as updating `M73`
progress lines with `klipper_estimator`), or updates file metadata and thumbnails—while keeping
your original upload untouched.

## Configuring `[processor.<name>]`

Each `[processor.<name>]` table in `orrery.toml` configures one processor or overrides a built-in
one:

| Option | Default | What it does |
|---|---|---|
| `extension` | `".gcode"` | File extension with its dot (such as `.gx` or `.gcode.3mf`); `.gcode` matches all G-code files |
| `command` | required | Program and initial arguments to run |
| `postprocess` | `"always"` | When the processor runs: `always`, `upload`, `print`, or `manual` |
| `priority` | `0` | Order when chaining processors; lower numbers run first |
| `timeout` | `300` | Seconds before Orrery aborts the processor |
| `enabled` | `true` | `false` disables the processor |

## Built-in processors

Orrery enables presets for common non-G-code print formats (`priority = -100` so they run first)
and G-code metadata extraction (`priority = -50` so it runs right after format conversion); see
[Presets](presets.md) for the exact generated settings:

| Processor | Format | Preset |
|---|---|---|
| `ufp` | Cura's `.ufp` files | `extension = ".ufp"`, `priority = -100`, `enabled = true` |
| `gcode_3mf` | Sliced plates exported as `.gcode.3mf` from OrcaSlicer or BambuStudio (plain `.3mf` projects aren't printable) | `extension = ".gcode.3mf"`, `priority = -100`, `enabled = true` |
| `bgcode` | PrusaSlicer's binary `.bgcode` files | `extension = ".bgcode"`, `priority = -100`, `enabled = true` |
| `gcode_metadata` | Reads slicer metadata and thumbnails from G-code | `extension = ".gcode"`, `priority = -50`, `enabled = true` |

To turn off a built-in processor (for example, so uploads of a non-G-code format are refused, or to
skip built-in metadata extraction), disable it in `[presets]` or set `enabled = false` in
`[processor.<name>]`:

```toml
[presets]
ufp = false
gcode_3mf = false
bgcode = false
```

### When processors run (`postprocess`)

- **`upload`**: Runs after a file is uploaded or found on disk.
- **`print`**: Runs right before a print starts if the file hasn't been processed by this processor
  yet or its cached output isn't found.
- **`always`**: Runs on upload, and also before a print starts for any file that wasn't processed
  yet or whose cached output isn't found (including files uploaded before you enabled the
  processor).
- **`manual`** (or **`never`**): Never runs automatically.

Whether an upload processor runs immediately or in the background depends on its `priority`:

- **`priority < 0`**: Runs synchronously during upload before the upload finishes.
- **`priority >= 0`**: Runs asynchronously in the background after the upload finishes, waiting
  while a print is active. Only one background processor runs at a time at low CPU and disk
  priority so prints aren't slowed down.

When a print starts, any pending processors with `postprocess = "print"` or `"always"` (regardless
of `priority`) run to completion before the print begins.

### Chaining processors

Processors run in `priority` order (alphabetical by name on ties).

- A processor with a non-G-code `extension` runs only on files matching that extension (longest match
  wins) and produces the G-code for Klipper to print.
- A processor with `extension = ".gcode"` (or omitted) runs on G-code files, including the G-code
  produced by an earlier processor in the chain (for example, `gcode_3mf` followed by
  `klipper_estimator`).

Each processor receives the latest G-code output from the previous step, and any G-code,
thumbnails, or metadata it produces updates the cached output for printing and downloading.

### Reprocessing files (`server.files.process`)

After upgrading `orrery`, `klipper_estimator`, or your printer's speed and acceleration limits, you
can reprocess files from their original uploads without re-uploading them:

- **`POST /server/files/process`** (`server.files.process`, requires `operator`):
  - **Single file (`filename`)**: Reprocesses one file. Set `force = false` to run only processors
    that haven't run yet (default `true` clears cached G-code, thumbnails, and metadata first so
    processors run cleanly from the original file). Pass `processors` (a list of processor names) to
    run only specific processors, or `async = true` to run in the background instead of waiting.
  - **Multiple files (`all = true` or `path` folder)**: Queues all matching printable files in the
    background queue (one at a time at low priority, pausing while a print is active) and returns
    `{"queued": <count>}`.
- **`GET /server/files/process/status`** (`server.files.process_status`, requires `viewer`):
  - Returns the list of enabled `processors` and the background `queue` state (`active`, `pending`,
    and `paused_for_print`).

## Writing a custom processor

Orrery runs `command` with two extra arguments: the input file path and a work folder. The program
writes any output files into the work folder and prints one JSON object to standard output:

```json
{
  "version": 1,
  "gcode": "model.gcode",
  "thumbnails": [{"file": "small.png", "width": 32, "height": 32}],
  "metadata": {"slicer": "PrusaSlicer", "estimated_time": 930}
}
```

- `gcode` is required when `extension` is set, and optional when `extension` is omitted: the
  processed G-code file in the work folder for Klipper to print.
- `thumbnails` is optional: PNG, JPEG, or QOI files in the work folder with their pixel dimensions.
- `metadata` is optional: fields from `server.files.metadata` to add or override.

The program exits with `0` on success and must not modify the input file. Any other exit code when
processing an upload rejects the upload and surfaces the program's error output.

Custom processors run as Orrery's user at low priority so they don't slow down a print.

## Examples

### Custom file format

Add a `[processor.<name>]` table with `extension` and `command` to support another file format:

```toml
[processor.gx]
extension = ".gx"
command = ["/opt/gx/gx-processor"]
```

### `klipper_estimator`

Orrery includes `orrery-processor-estimator` to run `klipper_estimator` as a processor. Turn on
the `klipper_estimator` preset in `[presets]`; see [Presets](presets.md) for all generated settings:

```toml
[presets]
klipper_estimator = true
```

When Klipper connects, Orrery writes a `klipper_estimator` config file automatically. You can also
override `command` in `[processor.klipper_estimator]` to pass `--config-file <path>` or
`--platform <rpi|linux|osx|auto>`.

If you enable [The update manager](update-manager.md), Orrery lists `klipper_estimator` there
automatically so you can install and update it from Fluidd or Mainsail. If you already use
`[analysis]` in `moonraker.conf`, see [Moonraker compatibility](moonraker-compat.md).
