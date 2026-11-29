# Regressions

Everything Moonraker does that Orrery doesn't do, or does worse, whether on purpose or not. Each
entry says why, and whether it's planned. Each entry has an id. A conformance case that shows
it is marked `known_regression: <id>`, and the entry lists its cases under **Cases:**; an entry
may have none. To fix a regression, remove its entry and the marks together.

Other kinds of entries go elsewhere (see the words in [Developing Orrery](development.md#words)):
a difference that loses nothing goes in [differences.md](differences.md), and something that
works but less well than it should is a [known issue](known-issues.md). For an overview, see
[Orrery compared with Moonraker](comparison.md).

## Entry format

```markdown
### <id>: <short title>

- **Area:** the component, such as config, API, or files
- **Moonraker:** what Moonraker does
- **Orrery:** what Orrery does instead
- **Why:** the reason, such as too much effort for now or out of scope
- **Cases:** the conformance cases that check it
```

## Entries

### no-login-sources: no LDAP, and no other login sources

- **Area:** API
- **Moonraker:** users log in with a name and password, from Moonraker's own users or, with
  `[ldap]`, from an LDAP server.
- **Orrery:** local users log in, and a trusted proxy can name a user it logged in
  (`logins` in differences.md). Login sources that are agents, such as LDAP, aren't built yet.
  `access.login` with another `source` than `moonraker` is refused, and `[ldap]` is ignored.
- **Why:** not built yet; see `docs/design/2026-11-21-logins.md`.
- **Cases:** none.

### no-trusted-hostnames: host names in `trusted_clients` are skipped

- **Area:** config
- **Moonraker:** `trusted_clients` takes host names as well as addresses and networks.
- **Orrery:** skips host names, with a warning: it doesn't look up names yet.
- **Why:** not built yet.
- **Cases:** none.

### partial-server-config: `server.config` leaves out components Orrery doesn't have

- **Area:** config
- **Moonraker:** `server.config` reports every option of every loaded component, with defaults.
- **Orrery:** it reports the options of Moonraker's default components, with Moonraker's
  defaults, in Moonraker's order, including options Orrery ignores, such as `ssl_port`. Sections
  of optional components that Orrery doesn't have, such as `[update_manager]` or `[power]`,
  aren't listed.
- **Why:** clients read values from this list: Fluidd reads `spoolman.server` to connect to
  Spoolman itself, and `data_store.temperature_store_size` for its charts. Matching Moonraker's
  whole list keeps clients that weren't checked working too. A listed option isn't a promise
  that Orrery uses it; this file lists what Orrery ignores.
- **Cases:** `server/config` passes.

### partial-metadata: some slicers get only basic metadata

- **Area:** files
- **Moonraker:** reads metadata from PrusaSlicer and its forks, Slic3r, Cura, BambuStudio,
  Simplify3D, KISSlicer, ideaMaker, IceSL, and Kiri:Moto. It also unpacks `.ufp` uploads, runs
  gcode file processors, and can add object definitions (`enable_object_processing`).
- **Orrery:** reads PrusaSlicer and its forks (SuperSlicer, OrcaSlicer, and others), Slic3r,
  Slic3r PE, BambuStudio, and Cura. A file from another slicer gets only the size, times, first
  layer height, and object height. Orrery reads `.ufp` files, but it has no file processors
  or object processing yet (docs/design/2026-11-27-file-tools.md).
- **Why:** these are the slicers most printers use. The others can be ported one at a time.
- **Cases:** `files/metadata`, `files/metadata_plain`, `files/metascan`.

### ufp-kept: a UFP file stays a UFP file, which a macro can't print

- **Area:** files
- **Moonraker:** unpacks an uploaded `.ufp` into `cube.gcode`, with its picture, and removes
  the UFP file. A macro can print it with `SDCARD_PRINT_FILE FILENAME=cube.gcode`.
- **Orrery:** keeps `cube.ufp`, and lists it under that name. Klipper prints its gcode from the
  cache, `.cache/cube.ufp.gcode`, which Orrery reports as `cube.ufp`. There's no `cube.gcode`,
  so the macro fails, and `SDCARD_PRINT_FILE FILENAME=cube.ufp` does too: Klipper doesn't see
  the file. Klipper's console shows `File opened:.cache/cube.ufp.gcode`. Fluidd's Download
  button saves the gcode, as `cube.gcode`, not the UFP file. Fluidd's editor opens the gcode, but
  its Save is refused, since the text would replace the UFP file; with Moonraker the file was
  `cube.gcode`, and could be edited.
- **Why:** Orrery keeps an upload as it was, and makes the gcode from it (user, 2026-11-27).
  A macro that prints a file by name, not through Orrery, is rare enough to leave (user,
  2026-11-27).
  See docs/design/2026-11-27-file-tools.md.
- **Cases:** none against Moonraker. Orrery's own tests, in `crates/orrery/tests/files.rs`, check
  UFP files.

### no-history-totals: history has no auxiliary totals

- **Area:** history
- **Moonraker:** the `[sensor]` and `[spoolman]` components track each auxiliary field with a
  strategy, such as collecting values or adding them up, and report totals in
  `auxiliary_totals`.
- **Orrery:** has no trackers, so `auxiliary_totals` is always empty. Agents set the fields
  themselves (`history-aux-fields` in differences.md).
- **Why:** not built yet.
- **Cases:** none.

### no-python-info: `machine.system_info` has no `python` field

- **Area:** API
- **Moonraker:** `system_info.python` gives the version of the Python that runs Moonraker.
- **Orrery:** leaves the field out. Orrery isn't a Python program, and a made-up version would
  mislead anyone who reads it.
- **Why:** there's no true value to give.
- **Cases:** `machine/system_info`.

### octoprint-partial: OctoPrint's settings report no webcam

- **Area:** API
- **Moonraker:** `/api/settings` reports a webcam from `[octoprint_compat]`'s `stream_url`,
  `flip_h`, `flip_v`, `rotate_90`, and `webcam_enabled`.
- **Orrery:** reports the webcam as off. The webcam options are ignored with a warning in
  `server.info`.
- **Why:** a client that shows a modern printer's webcam uses Moonraker's API (user,
  2026-11-27). See docs/design/2026-11-27-octoprint-compat.md.
- **Cases:** `octoprint/settings`.

### no-service-control: no systemd_cli or supervisord_cli provider

- **Area:** API
- **Moonraker:** with a systemd or supervisord `provider`, `machine.system_info` lists the
  services clients can control, with their state. `machine.services.*`, `machine.reboot`, and
  `machine.shutdown` control them.
- **Orrery:** has only `provider: systemd_dbus`, the default, which works over D-Bus and logind
  (`service-control` in differences.md). The `systemd_cli` and `supervisord_cli` providers
  aren't built yet. Without logind, or with `provider: none`, reboot and shutdown fail.
  Moonraker falls back to `sudo systemctl reboot`, with the sudo password it asks clients for.
- **Why:** service control comes in steps; see `docs/design/2026-11-19-service-control.md`.
- **Cases:** none: the conformance suite runs with `provider: none`.

### update-entry-types: no `web`, `zip`, or `python` entries, and no `apt-get` fallback

- **Area:** update manager
- **Moonraker:** updates `git_repo`, `web`, `zip`, `python`, and `executable` entries, and
  Debian packages through PackageKit or, without it, `sudo apt-get`.
- **Orrery:** the `orrery-updater` agent (`update-agent` in differences.md) updates `git_repo`
  and `executable` entries, their Python packages and `system_dependencies`, and the `system`
  entry. A `web`, `zip`, or `python` entry is left out, with a warning in `server.info`. Debian
  packages need PackageKit, and `orrery setup` adds the polkit rules for it.
- **Why:** the update manager design note (docs/design/2026-11-22-update-manager.md) decides
  the scope.
- **Cases:** none.

### no-zeroconf: Orrery doesn't announce itself on the local network

- **Area:** API
- **Moonraker:** with a `[zeroconf]` section, announces itself over mDNS as `_moonraker._tcp`,
  under `mdns_hostname` (the host name by default), so apps on the network can find the printer
  without its address. With `enable_ssdp: True` it also answers UPnP/SSDP searches, and serves
  the device description at `/server/zeroconf/ssdp`.
- **Orrery:** has no zeroconf, and ignores the section. Clients must be given the printer's
  address or name.
- **Why:** not built yet. Users who don't run their own DNS want it (user, 2026-11-28), so it's
  planned, with a design note first.
- **Cases:** none.
