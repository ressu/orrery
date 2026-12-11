# Moonraker compatibility

Orrery reads `moonraker.conf` for backwards compatibility if the file exists, and it uses
`[moonraker_compat]` in `orrery.toml` for behaviour that only Moonraker clients need.

`moonraker.conf` is optional. When both `moonraker.conf` and `orrery.toml` set the same option,
`orrery.toml` wins.

## `[moonraker_compat]`

Compatibility is on by default when `moonraker.conf` exists or `[moonraker_compat]` is in
`orrery.toml`. To turn it off even when `moonraker.conf` is present, set `enabled = false`:

```toml
[moonraker_compat]
enabled = true
legacy_key_role = "admin"
override_user_source = true
register_remote_methods = true
power_operations_as_admin = true
override_version = "v0.9.0-0-orrery"
```

| Option | Default | What it does |
|---|---|---|
| `enabled` | `true` when `moonraker.conf` or `[moonraker_compat]` exists | Turns compatibility features on or off. With `false`, all options below are off, though `moonraker_conf` still locates `moonraker.conf` |
| `moonraker_conf` | `moonraker.conf` in `orrery.toml`'s folder | Path to `moonraker.conf`. A relative path is relative to `orrery.toml`'s folder, and `~` is the printer user's home |
| `legacy_key_role` | `"admin"` | Role of Moonraker's `moonraker` API key. Set `false` to remove that key |
| `override_user_source` | `true` | Reports local users' source as `moonraker` so Fluidd offers password changes and user deletion |
| `register_remote_methods` | `true` | Registers Moonraker's remote methods, such as `shutdown_machine`, for Klipper macros; see [Moonraker's remote methods](actions.md#moonrakers-remote-methods) |
| `power_operations_as_admin` | `true` | Lets Klipper G-code macros run `shutdown_machine` and `reboot_machine` as `admin`. Klipper's connection has the `operator` role and power operations require `admin` by default, so this lets shutdown and reboot macros work while Klipper stays `operator` |
| `override_version` | unset | Moonraker version reported in `server.info`. Unset gives Mobileraker `v0.9.0-0-orrery-<version>` and other clients `orrery-<version>`. A string sends that version to every client; `false` sends Orrery's version to every client |

Mobileraker shows cameras only when it sees Moonraker v0.8.0 or later, and it can't parse
Orrery's version string. It identifies itself as `Mobileraker-android` or `Mobileraker-ios`, so
Orrery sends it a Moonraker-style version by default.

> [!NOTE]
> For security, set `legacy_key_role = false` once every program has its own API key or login in
> `orrery.toml`. Leaving the shared `moonraker` key enabled gives any program that holds it
> `admin` access.

## `moonraker.conf` sections and translation

Orrery reads these sections from `moonraker.conf` and maps them to `orrery.toml` settings.
Unsupported options stay in `server.config` for clients that inspect them.

| `moonraker.conf` | `orrery.toml` target | Supported options | Unsupported options (kept in `server.config`) |
|---|---|---|---|
| `[server]` | `[server]` | `host`, `port`, `klippy_uds_address`, `max_upload_size`, `use_xheaders` | `ssl_port`, `ssl_certificate_path`, `ssl_key_path`, `route_prefix`, `enable_debug_logging`, `max_websocket_connections` |
| `[file_manager]` | `[file_manager]` | `enable_config_write_access`, `queue_gcode_uploads`, `file_system_observer`, `enable_observer_warnings` | `enable_object_processing`, `default_metadata_parser_timeout`, `enable_inotify_warnings`, `check_klipper_config_path`, `config_path`, `log_path` |
| `[job_queue]` | `[job_queue]` | `load_on_startup`, `automatic_transition`, `job_transition_delay`, `job_transition_gcode` | None |
| `[machine]` | `[machine]` | `provider`, `shutdown_action` | `sudo_password`, `force_validation`, `validate_service`, `validate_config` |
| `[data_store]` | `[data_store]` | `temperature_store_size`, `gcode_store_size` | None |
| `[database]` | `[database]` | `database_path` | `enable_database_debug` |
| `[webcam <name>]` | `[webcam.<name>]` | All webcam options (`stream_url`, `snapshot_url`, `service`, `enabled`, `location`, `icon`, `aspect_ratio`, `target_fps`, `target_fps_idle`, `flip_horizontal`, `flip_vertical`, `rotation`); merges with database webcams | None |
| `[authorization]` | `[authorization]` | `force_logins`, `login_timeout`, `max_login_attempts`, `trusted_proxies`, `cors_domains` | `default_source` (use `override_user_source` in `[moonraker_compat]` instead) |
| `[authorization] trusted_clients` | `[authorization.networks]` | Maps listed networks to `admin` if `[authorization.networks]` isn't set, and acts as `trusted_proxies` if `trusted_proxies` isn't set | — |
| `[authorization] enable_api_key` | `[moonraker_compat] legacy_key_role` | `True` gives `admin`; `False` disables the `moonraker` key (using `enable_api_key` in `orrery.toml` is an error) | — |
| `[zeroconf]` | `[avahi]` | `mdns_hostname` (enables Avahi mDNS discovery; see [Avahi discovery](avahi.md)) | `enable_ssdp = true` (logs a warning because Orrery doesn't support SSDP) |
| `[spoolman]` | `[spoolman]` | `server`, `sync_rate` (starts `orrery-spoolman` when `server` is set; see [Spoolman](spoolman.md)) | None |
| `[update_manager]` and `[update_manager <name>]` | `[update_manager]` and `[update_manager.<name>]` | `git_repo` and `executable` entries; see [The update manager](update-manager.md) | `archive` entries and Orrery-only options (`preflight`, `checksums`, `programs`, `asset`, `install`, `upgrade`) are ignored with a warning |
| `[button <name>]` | `[button.<name>]` | Single-`call_method` Jinja templates with fixed arguments; see [Buttons](buttons.md) | Complex templates are skipped with a warning |
| `[octoprint_compat]` | `[octoprint_compat]` | Section presence enables OctoPrint compatibility; see [OctoPrint's API](octoprint.md) | `enable_ufp` and webcam options (`flip_h`, `flip_v`, `rotate_90`, `stream_url`, `webcam_enabled`) are ignored with a warning |
| `[analysis]` | `[presets] klipper_estimator = true`, `[processor.klipper_estimator]`, and `[update_manager.klipper_estimator]` | `enable_auto_analysis`, `estimator_timeout`, `platform`, `estimator_config`, `enable_estimator_updates`; see [Presets](presets.md) | `auto_dump_default_config` (Orrery refreshes the cached config when Klipper connects) |

### Unsupported `moonraker.conf` sections

Orrery doesn't act on Moonraker sections that aren't in the table above, such as `[announcements]`,
`[secrets]`, `[power <name>]`, `[sensor <name>]`, `[notifier <name>]`, `[mqtt]`, `[timelapse]`,
`[wled <name>]`, or `[simplyprint]`. Their values stay in `server.config` so clients that inspect
them still see them. For features like power control or notifications, use [Agents](agents.md) or
[Actions](actions.md) in `orrery.toml`.

### Button template conversion

Moonraker's buttons use Jinja templates. In `moonraker.conf`, Orrery converts a template that
calls one `call_method` with fixed arguments:

```ini
[button SKSM]
pin: !gpio72
on_press:
  {% do call_method("machine.shutdown") %}
```

Orrery maps that button to the built-in `shutdown` action. Any other template, such as one with
`{% if %}` or multiple calls, is skipped with a warning; configure those buttons in
`orrery.toml` instead.

### `server.analysis.*` compatibility

When `[moonraker_compat]` is enabled and `klipper_estimator` is configured (via `[presets]`,
`[analysis]`, or `[processor.klipper_estimator]`), Orrery includes `"analysis"` in `server.info`'s
`components` and exposes Moonraker's `analysis` endpoints on top of Orrery's file-processing
pipeline:

- **`GET /server/analysis/status`** (`server.analysis.status`): reports `estimator_executable`,
  `estimator_ready`, `estimator_version`, `estimator_config_exists`, and `using_default_config`.
- **`POST /server/analysis/process`** (`server.analysis.process`): reprocesses `filename` with
  `klipper_estimator` (honoring `force`, defaulting to `false`, and optional `estimator_config`).
- **`POST /server/analysis/estimate`** (`server.analysis.estimate`): ensures `filename` has been
  processed by `klipper_estimator` and returns the cached estimation metadata.
