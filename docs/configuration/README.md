# Configuring Orrery

Orrery's settings go in `orrery.toml`, in the printer's config folder, `~/printer_data/config`.

Orrery also reads `moonraker.conf`, and uses the settings it understands, so a printer that ran
Moonraker works without changes. When both files set an option, `orrery.toml` wins. Write new
settings in `orrery.toml`: some work only there, such as roles for networks, API keys, and
agents.

Moonraker never reads `orrery.toml`, so if you go back to Moonraker, your `moonraker.conf` is as
you left it.

Orrery reads its config when it starts. After you change a config file, restart Orrery:

```
sudo systemctl restart orrery
```

## Pages

| Page | What it covers |
|---|---|
| [Access and logins](access.md) | Roles, trusted networks, API keys, users, proxies, and Moonraker compatibility |
| [Actions](actions.md) | Named steps that buttons, macros, and clients run |
| [Agents](agents.md) | Programs that add features to Orrery, and how Orrery starts them |
| [Avahi discovery](avahi.md) | Announcing Orrery on the local network with `avahi-daemon` |
| [Buttons](buttons.md) | Buttons on the printer computer's GPIO lines |
| [Metrics](metrics.md) | Orrery's and the printer's numbers for Prometheus |
| [OctoPrint's API](octoprint.md) | Uploading and printing from PrusaSlicer and other slicers |
| [Readers](readers.md) | Printing Cura's UFP files, sliced 3MF files, PrusaSlicer's binary gcode, and other formats |
| [Spoolman](spoolman.md) | Connecting Orrery to a Spoolman server |
| [The update manager](update-manager.md) | Updates for Klipper, Orrery, and other software, from Fluidd and Mainsail |

The rest of this page explains `orrery.toml`, and lists the options Orrery reads from
Moonraker's sections.

## `orrery.toml`

`orrery.toml` is a [TOML](https://toml.io) file. It uses Moonraker's section and option names,
so you can move a setting from `moonraker.conf` by copying it:

```toml
[server]
port = 7125

[file_manager]
queue_gcode_uploads = true
```

A section with a name, such as `[webcam front]` in `moonraker.conf`, is a table inside a table
in `orrery.toml`:

```toml
[webcam.front]
service = "mjpegstreamer"
stream_url = "/webcam/?action=stream"
```

Values have TOML's types:

- Text goes in quotes: `service = "mjpegstreamer"`.
- Numbers and `true` or `false` don't: `port = 7125`, `enabled = false`.
- Lists go in brackets: `admin = ["192.168.1.0/24", "10.8.0.1"]`.

A value of the wrong type stops Orrery, with an error that names the option. For example,
`port = "7125"` is an error, because Orrery expects a number there.

To read `orrery.toml` from another place, start Orrery with `-c <path>`, or set
`ORRERY_CONFIG`. Orrery then stops if the file isn't there.

## Moonraker's sections

Orrery reads these options from Moonraker's sections, in either file. They mean what they mean
in [Moonraker's documentation](https://moonraker.readthedocs.io/en/latest/configuration/).
Orrery doesn't use Moonraker's other options, such as `ssl_port`, but it keeps them in
`server.config`, where clients can read them.

### `[server]`

| Option | Default | What it does |
|---|---|---|
| `host` | `0.0.0.0` | The address Orrery listens on. `0.0.0.0` means every network |
| `port` | `7125` | The port Orrery listens on |
| `klippy_uds_address` | `~/printer_data/comms/klippy.sock` | Klipper's API socket |
| `max_upload_size` | `1024` | The largest upload, in MiB |
| `use_xheaders` | `true` | Whether Orrery reads a proxy's `X-Real-Ip` and `X-Forwarded-For`; see [Proxies](access.md#proxies) |
| `config_edits` | `true` | Orrery's own, only in `orrery.toml`. `false` stops Orrery from editing `orrery.toml`, such as for `orrery key create`; see [API keys](access.md#api-keys) |

Orrery does not serve HTTPS natively and does not implement `route_prefix`. Put a reverse proxy
in front of Orrery for TLS or to serve multiple instances under path prefixes; for example, with
Caddy:

```caddyfile
printer.local {
    handle_path /printer1/* {
        reverse_proxy 127.0.0.1:7125
    }
    handle_path /printer2/* {
        reverse_proxy 127.0.0.1:7126
    }
}
```

`handle_path` strips the prefix before forwarding both HTTP requests and WebSocket upgrades, so
each Orrery instance stays at `/`.

### `[file_manager]`

| Option | Default | What it does |
|---|---|---|
| `enable_config_write_access` | `true` | Whether clients can change files in the config folder |
| `queue_gcode_uploads` | `false` | Whether an uploaded file with "print" checked goes to the job queue |
| `file_system_observer` | `inotify` | How Orrery notices files that change on disk, or `none` |
| `enable_observer_warnings` | `true` | Whether Orrery warns when it can't watch a folder |

### `[job_queue]`

| Option | Default | What it does |
|---|---|---|
| `load_on_startup` | `false` | Whether the queue starts when Orrery starts |
| `automatic_transition` | `false` | Whether the next job starts by itself when one ends |
| `job_transition_delay` | `0.01` | Seconds to wait between jobs |
| `job_transition_gcode` | none | Gcode to run between jobs |

### `[webcam <name>]`

Each section is one webcam. In `orrery.toml`, write `[webcam.<name>]`.

| Option | Default | What it does |
|---|---|---|
| `stream_url` | required | The address of the webcam's stream |
| `snapshot_url` | none | The address of a still picture |
| `service` | `mjpegstreamer` | The kind of stream, such as `webrtc-camerastreamer` |
| `enabled` | `true` | Whether clients show the webcam |
| `location` | `printer` | Where the webcam is |
| `icon` | `mdiWebcam` | The icon clients show |
| `aspect_ratio` | `4:3` | The picture's shape |
| `target_fps` | `15` | Frames per second while printing |
| `target_fps_idle` | `5` | Frames per second otherwise |
| `flip_horizontal`, `flip_vertical` | `false` | Whether to mirror the picture |
| `rotation` | `0` | Degrees to turn the picture: `0`, `90`, `180`, or `270` |

Webcams added from Fluidd or Mainsail are kept in Orrery's database, not in a config file.

### `[machine]`

| Option | Default | What it does |
|---|---|---|
| `provider` | `systemd_dbus` | How Orrery controls services. It's the only one Orrery has |
| `shutdown_action` | `poweroff` | What "shut down" does: `poweroff` or `halt` |

### `[data_store]`

| Option | Default | What it does |
|---|---|---|
| `temperature_store_size` | `1200` | How many temperature readings Orrery keeps for graphs |
| `gcode_store_size` | `1000` | How many lines of the console Orrery keeps |

### `[database]`

| Option | Default | What it does |
|---|---|---|
| `database_path` | `~/printer_data/database` | The folder for Orrery's database, `orrery.redb` |

### `[authorization]`, `[button <name>]`, `[octoprint_compat]`, `[spoolman]`, and `[update_manager]`

These have pages of their own: [Access and logins](access.md), [Buttons](buttons.md),
[OctoPrint's API](octoprint.md), [Spoolman](spoolman.md), and
[The update manager](update-manager.md).

### Translating `moonraker.conf` sections

When Orrery reads a legacy `moonraker.conf`, these sections and options map to `orrery.toml`:

| `moonraker.conf` | `orrery.toml` | Notes |
|---|---|---|
| `[zeroconf]` | `[avahi]` | Enables Avahi mDNS discovery; `[avahi] enabled = false` overrides it |
| `[zeroconf] mdns_hostname` | `[avahi] mdns_hostname` | |
| `[zeroconf] enable_ssdp` | — | Not supported; `true` logs a warning in `server.info` |

## Orrery's own sections

These work only in `orrery.toml`:

| Section | Page |
|---|---|
| `[authorization.networks]`, `[authorization.keys]`, `[authorization.users]`, `[authorization.proxy_login]` | [Access and logins](access.md) |
| `[avahi]` | [Avahi discovery](avahi.md) |
| `[moonraker_compat]` | [Moonraker compatibility](access.md#moonraker-compatibility) |
| `[agent.<name>]` | [Agents](agents.md) |
| `[action.<name>]` | [Actions](actions.md) |
| `[reader.<name>]` | [Readers](readers.md) |
| `[metrics]` | [Metrics](metrics.md) |
| `[setup]` | What `sudo orrery setup` sets up besides the service: [Removing old logs](../install.md#removing-old-logs) |

## Command-line options

You rarely need these, since the defaults fit a standard printer. When you give `-d` or `-c` to
`sudo ~/orrery/orrery setup`, setup writes them into Orrery's service. Without them, setup
keeps the ones the service has, and its first line names the `orrery.toml` it reads.

| Option | Or the variable | Default | What it sets |
|---|---|---|---|
| `-d`, `--data <folder>` | `ORRERY_DATA_PATH` | `~/printer_data` | The printer's data folder |
| `-c`, `--config <file>` | `ORRERY_CONFIG` | `config/orrery.toml` in the data folder | Orrery's config file. `moonraker.conf` is in the same folder, unless [`moonraker_conf`](access.md#moonraker-compatibility) names another |
| `-l`, `--log <file>` | | `logs/orrery.log` in the data folder | The log file |
| `-n`, `--no-log` | | off | Log only to the terminal |
| `-u`, `--socket <file>` | `ORRERY_SOCKET` | `comms/moonraker.sock` in the data folder | The unix socket for local tools and agents |
| `-v`, `--verbose` | | off | More detail in the log |
