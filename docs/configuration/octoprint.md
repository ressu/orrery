# OctoPrint's API

PrusaSlicer has no Moonraker printer type, so it sends prints to Klipper printers as it would to
OctoPrint. Orrery answers the part of OctoPrint's API that slicers use, covering PrusaSlicer,
OrcaSlicer, SuperSlicer, and Cura's OctoPrint plugin.

To turn it on, add `[octoprint_compat]` to `orrery.toml`:

```toml
[octoprint_compat]
```

For slicer setup instructions, see [Connecting PrusaSlicer, OrcaSlicer, and
Cura](../operations.md#connecting-prusaslicer-orcaslicer-and-cura). For legacy
`[octoprint_compat]` options in `moonraker.conf`, see [Moonraker
compatibility](moonraker-compat.md).

## What it does

| Path | What it does | Role |
|---|---|---|
| `GET /api/version`, `GET /api/server` | Connection test | `viewer` |
| `POST /api/files/local` | Uploads a file and prints it with "Upload and print" (honors `[file_manager] queue_gcode_uploads`) | `operator` |
| `POST /api/files/moonraker/<root>/<path>` | Prints an uploaded file, or queues it while a print runs | `operator` |
| `POST /api/printer/command` | Sends G-code | `operator` |
| `GET /api/printer`, `GET /api/job` | Printer state and bed/extruder temperatures | `viewer` |
| `GET /api/settings`, `GET /api/printerprofiles`, `GET /api/currentuser`, `POST /api/login` | Settings and user endpoints read by Cura's plugin when connecting | `viewer` |

Moonraker lets any client with access use every path. In Orrery, each path requires its role.

Cura's plugin sees that OctoPrint's UFP plugin is available and sends UFP files, which Orrery
prints with their thumbnail; see [Processors](processors.md). To make Cura send plain G-code instead,
turn off the `ufp` preset with `ufp = false` in `[presets]` in `orrery.toml` (see [Presets](presets.md)).

## How it differs from Moonraker

- **Version string:** `/api/version` answers `OctoPrint (Orrery <version>)` instead of
  `OctoPrint (Moonraker <version>)`. Slicers check only that it starts with `OctoPrint`.
- **Caller identity:** `/api/currentuser` and `/api/login` report the user, key, or network
  address, and set `admin: true` only for `admin`. Moonraker reports every caller as an admin
  named `_api`.
- **No webcam in `/api/settings`:** `/api/settings` reports the webcam as off. Clients that show
  webcams use Moonraker's webcam API instead.
