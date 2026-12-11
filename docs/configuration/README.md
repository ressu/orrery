# Configuring Orrery

Orrery's settings live in `orrery.toml`, inside `~/printer_data/config`.

Orrery reads its config when it starts. After you edit `orrery.toml`, restart Orrery:

```bash
sudo systemctl restart orrery
```

If you came from Moonraker, Orrery also reads `moonraker.conf` for backwards compatibility if it
exists, and `orrery.toml` wins when both set an option. See [Moonraker
compatibility](moonraker-compat.md) for `[moonraker_compat]` and how `moonraker.conf` settings
map to `orrery.toml`.

## `orrery.toml` format

`orrery.toml` is a [TOML](https://toml.io) file:

```toml
[server]
port = 7125

[file_manager]
queue_gcode_uploads = true
```

A named section, such as a webcam, is a dotted subtable:

```toml
[webcam.front]
service = "mjpegstreamer"
stream_url = "/webcam/?action=stream"
```

Values use TOML's types:

- Text goes in quotes: `service = "mjpegstreamer"`.
- Numbers and booleans don't: `port = 7125`, `enabled = false`.
- Lists go in brackets: `admin = ["192.168.1.0/24", "10.8.0.1"]`.

A value of the wrong type stops Orrery at startup with an error naming the option. For example,
`port = "7125"` fails because `port` expects a number.

To read `orrery.toml` from another path, start Orrery with `-c <path>` or set `ORRERY_CONFIG`;
see [Command-line reference](../cli.md).

## Core sections

### `[server]`

| Option | Default | What it does |
|---|---|---|
| `host` | `0.0.0.0` | Address Orrery listens on. `0.0.0.0` listens on every network |
| `port` | `7125` | Port Orrery listens on |
| `klippy_uds_address` | `~/printer_data/comms/klippy.sock` | Klipper's API socket |
| `max_upload_size` | `1024` | Largest upload, in MiB |
| `use_xheaders` | `true` | Reads a proxy's `X-Real-Ip` and `X-Forwarded-For`; see [Access and logins](access.md#proxies) |
| `config_edits` | `true` | Lets `orrery key` commands edit `orrery.toml`. Set `false` to block those edits |

By design, Orrery doesn't serve HTTPS or handle `route_prefix` itself. Put a reverse proxy in
front of Orrery for TLS or path prefixes; see [Reverse proxy](../operations.md#reverse-proxy).

### `[file_manager]`

| Option | Default | What it does |
|---|---|---|
| `enable_config_write_access` | `true` | Lets clients change files in the config folder |
| `queue_gcode_uploads` | `false` | Adds an uploaded file with "print" checked to the job queue |
| `file_system_observer` | `inotify` | How Orrery watches files on disk, or `none` |
| `enable_observer_warnings` | `true` | Warns when Orrery can't watch a folder |

### `[job_queue]`

| Option | Default | What it does |
|---|---|---|
| `load_on_startup` | `false` | Starts the queue when Orrery starts |
| `automatic_transition` | `false` | Starts the next job automatically when one ends |
| `job_transition_delay` | `0.01` | Seconds to wait between jobs |
| `job_transition_gcode` | none | G-code to run between jobs |

### `[webcam.<name>]`

Each table defines one webcam. Webcams added from Fluidd or Mainsail are stored in Orrery's
database instead of `orrery.toml`.

| Option | Default | What it does |
|---|---|---|
| `stream_url` | required | Address of the webcam's stream |
| `snapshot_url` | none | Address of a still picture |
| `service` | `mjpegstreamer` | Stream type, such as `webrtc-camerastreamer` |
| `enabled` | `true` | Shows the webcam in clients |
| `location` | `printer` | Where the webcam is mounted |
| `icon` | `mdiWebcam` | Icon shown in clients |
| `aspect_ratio` | `4:3` | Picture aspect ratio |
| `target_fps` | `15` | Frames per second while printing |
| `target_fps_idle` | `5` | Frames per second while idle |
| `flip_horizontal` | `false` | Mirrors the picture horizontally |
| `flip_vertical` | `false` | Mirrors the picture vertically |
| `rotation` | `0` | Degrees to rotate the picture: `0`, `90`, `180`, or `270` |

### `[machine]`

| Option | Default | What it does |
|---|---|---|
| `provider` | `systemd_dbus` | How Orrery controls services (`systemd_dbus` or `none`) |
| `shutdown_action` | `poweroff` | What shutdown runs: `poweroff` or `halt` |

### `[data_store]`

| Option | Default | What it does |
|---|---|---|
| `temperature_store_size` | `1200` | Number of temperature readings kept for graphs |
| `gcode_store_size` | `1000` | Number of console lines kept |

### `[database]`

| Option | Default | What it does |
|---|---|---|
| `database_path` | `~/printer_data/database` | Folder for Orrery's database, `orrery.redb` |
| `backup_interval` | `7d` | How often Orrery creates an automatic backup (`0` or `0s` disables) |
| `backup_count` | `3` | Maximum number of automatic backups to keep (`0` disables automatic backups) |

### `[setup]`

Options used by `sudo ~/orrery/orrery setup`:

| Option | Default | What it does |
|---|---|---|
| `install_service_alias` | `true` with Moonraker compatibility | Makes `orrery setup` alias `moonraker.service` to `orrery.service` |
| `klipper_plugin` | `true` when `[lighting.*]` is configured | Symlinks `klipper/orrery.py` into `~/klipper/klippy/extras/orrery.py` |
| `log_cleanup` | `false` | Enables daily cleanup of files in `~/printer_data/logs` untouched for 14 days |

Command-line flags (`--alias-moonraker` / `--no-alias-moonraker`, `--klipper-plugin` /
`--no-klipper-plugin`, `--log-cleanup` / `--no-log-cleanup`) override `orrery.toml`; see
[Installing](../install.md).

## Feature sections

- [Access and logins](access.md): `[authorization]`, networks, API keys, users, and proxies
- [Actions](actions.md): `[action.<name>]`
- [Agents](agents.md): `[agent.<name>]`
- [Avahi discovery](avahi.md): `[avahi]`
- [Buttons](buttons.md): `[button.<name>]`
- [Lighting](lighting.md): `[lighting.controller.<name>]`, `[lighting.animation.<name>]`, and `[lighting.scene.<name>]`
- [Metrics](metrics.md): `[metrics]`
- [Moonraker compatibility](moonraker-compat.md): `[moonraker_compat]` and `moonraker.conf`
  translation
- [OctoPrint's API](octoprint.md): `[octoprint_compat]`
- [Presets](presets.md): `[presets]`
- [Processors](processors.md): `[processor.<name>]`
- [Spoolman](spoolman.md): `[spoolman]`
- [The update manager](update-manager.md): `[update_manager]` and `[update_manager.<name>]`
