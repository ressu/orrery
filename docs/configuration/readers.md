# Readers

Klipper prints G-code. A reader lets Orrery print another file format by extracting the G-code,
metadata, and thumbnails into a cache while keeping the uploaded file under its original name.

For how Fluidd and Mainsail display `.gcode.3mf`, `.bgcode`, and `.ufp` files, see [Using
`.gcode.3mf`, `.bgcode`, and `.ufp` in Fluidd and
Mainsail](../operations.md#using-gcode3mf-bgcode-and-ufp-in-fluidd-and-mainsail).

## Built-in readers

| Reader | Format | Default |
|---|---|---|
| `ufp` | Cura's `.ufp` files | enabled |
| `gcode_3mf` | Sliced plates exported as `.gcode.3mf` from OrcaSlicer or BambuStudio (plain `.3mf` projects aren't printable) | enabled |
| `bgcode` | PrusaSlicer's binary `.bgcode` files | enabled |

To turn off a built-in reader so uploads of that format are refused, set `enabled = false`:

```toml
[reader.ufp]
enabled = false

[reader.gcode_3mf]
enabled = false

[reader.bgcode]
enabled = false
```

## Adding a custom reader

Add a `[reader.<name>]` table in `orrery.toml` with its file extension and command:

```toml
[reader.gx]
extension = ".gx"
command = ["/opt/gx/gx-reader"]
```

| Option | Default | What it does |
|---|---|---|
| `extension` | Built-in extension for `ufp`, `gcode_3mf`, `bgcode`; required otherwise | File extension with the dot (can have multiple parts, such as `.gcode.3mf`) |
| `command` | Built-in reader for `ufp`, `gcode_3mf`, `bgcode`; required otherwise | Program and initial arguments to run |
| `timeout` | `300` | Seconds before Orrery aborts reading the file |
| `enabled` | `true` | `false` disables the reader |

Orrery runs `command` with two extra arguments: the input file path and a work folder. The
program writes output files into the work folder and prints one JSON object to standard output:

```json
{
  "version": 1,
  "gcode": "model.gcode",
  "thumbnails": [{"file": "small.png", "width": 32, "height": 32}],
  "metadata": {"slicer": "PrusaSlicer", "estimated_time": 930}
}
```

- `gcode` is required: the G-code file in the work folder for Klipper to print.
- `thumbnails` lists PNG, JPEG, or QOI files in the work folder with their pixel dimensions.
- `metadata` uses the field names from `server.files.metadata`; Orrery keeps the fields it
  recognizes.

The program exits with `0` on success. Any other exit code rejects the upload and surfaces the
program's error output.

Custom readers run as Orrery's user at low priority so they don't slow down a print, and they
must not modify the input file.
