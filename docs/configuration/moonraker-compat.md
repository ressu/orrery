# Moonraker compatibility

Orrery reads `moonraker.conf` for backwards compatibility if the file exists, and it uses
`[moonraker_compat]` in `orrery.toml` for behaviour that only Moonraker clients need.

`moonraker.conf` is optional. When both `moonraker.conf` and `orrery.toml` set the same option,
`orrery.toml` wins.

## `[moonraker_compat]`

Compatibility is on by default unless you set `enabled = false` in `orrery.toml`:

```toml
[moonraker_compat]
enabled = true
legacy_key_role = "admin"
user_source_fix = true
service_alias = true
remote_methods = true
klipper_shutdown = true
moonraker_version = "v0.9.0-0-orrery"
```

| Option | Default | What it does |
|---|---|---|
| `enabled` | `true` | Turns compatibility features on or off. With `false`, all options below are off, though `moonraker_conf` still locates `moonraker.conf` |
| `moonraker_conf` | `moonraker.conf` in `orrery.toml`'s folder | Path to `moonraker.conf`. A relative path is relative to `orrery.toml`'s folder, and `~` is the printer user's home |
| `legacy_key_role` | `"admin"` | Role of Moonraker's `moonraker` API key. Set `false` to remove that key |
| `user_source_fix` | `true` | Reports local users' source as `moonraker` so Fluidd offers password changes and user deletion |
| `service_alias` | `true` | Makes `sudo orrery setup` alias `moonraker.service` to `orrery.service` |
| `remote_methods` | `true` | Registers Moonraker's remote methods, such as `shutdown_machine`, for Klipper macros; see [Moonraker's remote methods](actions.md#moonrakers-remote-methods) |
| `klipper_shutdown` | `true` | Runs `shutdown_machine` and `reboot_machine` from Klipper as `admin` |
| `moonraker_version` | unset | Moonraker version reported in `server.info`. Unset gives Mobileraker `v0.9.0-0-orrery-<version>` and other clients `orrery-<version>`. A string sends that version to every client; `false` sends Orrery's version to every client |

Mobileraker shows cameras only when it sees Moonraker v0.8.0 or later, and it can't parse
Orrery's version string. It identifies itself as `Mobileraker-android` or `Mobileraker-ios`, so
Orrery sends it a Moonraker-style version by default.

Once every program has its own key or login in `orrery.toml`, set `legacy_key_role = false`.

## `moonraker.conf` sections and translation

Orrery reads these sections from `moonraker.conf` and maps them to `orrery.toml` settings:

| `moonraker.conf` | `orrery.toml` target | Notes |
|---|---|---|
| `[server]`, `[file_manager]`, `[job_queue]`, `[machine]`, `[data_store]`, `[database]` | Same section name | Supported options match [Configuring Orrery](README.md); unsupported options stay in `server.config` for clients |
| `[webcam <name>]` | `[webcam.<name>]` | Configured webcams merge with database webcams; see [Webcams](README.md#webcamname) |
| `[authorization]` | `[authorization]` | `force_logins`, `login_timeout`, `max_login_attempts`, `trusted_proxies`, and `cors_domains` map directly; see [Access and logins](access.md) |
| `[authorization] trusted_clients` | `[authorization.networks]` | Maps listed networks to `admin` if `[authorization.networks]` isn't set, and acts as `trusted_proxies` if `trusted_proxies` isn't set |
| `[authorization] enable_api_key` | `[moonraker_compat] legacy_key_role` | `True` gives `admin`; `False` disables the `moonraker` key. Using `enable_api_key` in `orrery.toml` is an error |
| `[zeroconf]` | `[avahi]` | Enables Avahi mDNS discovery and maps `mdns_hostname`. `enable_ssdp = true` logs a warning because Orrery doesn't support SSDP; see [Avahi discovery](avahi.md) |
| `[spoolman]` | `[spoolman]` | Starts `orrery-spoolman` when `server` is set; see [Spoolman](spoolman.md) |
| `[update_manager]` and `[update_manager <name>]` | `[update_manager]` and `[update_manager.<name>]` | `git_repo` and `executable` entries work. `archive` entries and Orrery-only options (`preflight`, `checksums`, `programs`, `asset`, `install`, `upgrade`) are ignored in `moonraker.conf` with a warning; see [The update manager](update-manager.md) |
| `[button <name>]` | `[button.<name>]` | Converts single-`call_method` Jinja templates with fixed arguments into actions; complex templates are skipped with a warning; see [Buttons](buttons.md) |
| `[octoprint_compat]` | `[octoprint_compat]` | Enables OctoPrint compatibility. `enable_ufp` and webcam options (`flip_h`, `flip_v`, `rotate_90`, `stream_url`, `webcam_enabled`) are ignored with a warning; see [OctoPrint's API](octoprint.md) |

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
