# Changelog

What changes in each release of orrery. Read it before you update, so you know what to expect.

Fluidd and Mainsail link to the release page on GitHub, which shows the same notes.

## 0.5.0 (2026-12-12)

### Added

- Periodic database backups (`[database]` `backup_interval`, `backup_keep`, `backup_path`) with
  atomic writes and `orrery database restore`.
- `[presets]` in `orrery.toml` turns bundled processors and update-manager entries on or off with
  boolean switches (`ufp`, `gcode_3mf`, `bgcode`, and `gcode_metadata` on by default;
  `klipper_estimator` off by default). See [Presets](docs/configuration/presets.md).
- `[processor.<name>]` chains file converters, G-code metadata/thumbnail extraction, and G-code
  post-processors in `priority` order (`< 0` synchronously on upload, `>= 0` asynchronously in the
  background at low CPU and disk priority, and pending processors before a print starts). See
  [Processors](docs/configuration/processors.md).
- `klipper_estimator` integration via `orrery-processor-estimator`, automatic estimator config
  generation when Klipper connects, `[analysis]` compatibility from `moonraker.conf`, and automatic
  `orrery-updater` listing when `[presets] klipper_estimator = true` (or `[analysis]`) is active.
- `POST /server/files/process` (`server.files.process`) and `GET /server/files/process/status`
  (`server.files.process_status`) for reprocessing single files or queuing bulk background runs, plus
  Moonraker `server.analysis.status`, `server.analysis.process`, and `server.analysis.estimate`
  compatibility for Fluidd and Mainsail.
- `orrery self-update --force` and `orrery self-update --version <version>` now work on development
  builds, falling back to `ressu/orrery` when no release record is present. `--version` accepts
  versions with or without a leading `v`.
- Browser caching and conditional requests for HTTP file downloads: responses include `ETag`,
  `Last-Modified`, and `Cache-Control` (`private, max-age=3600` for thumbnails and
  `private, no-cache` for other files), and honor `If-None-Match`, `If-Modified-Since` (`304 Not
  Modified`), and `If-Range`. CORS responses also include `Vary: Origin` and
  `Access-Control-Max-Age`.
- Gzip compression for HTTP JSON and plain-text responses larger than 1 KiB when the client sends
  `Accept-Encoding: gzip`, and `X-Forwarded-Proto` support on upload `Location` headers from
  trusted proxies.

### Changed

- `[reader.<name>]` is replaced by `[processor.<name>]` (using `extension` to select formats and
  `priority = -100` for the built-in `ufp`, `gcode_3mf`, and `bgcode` presets).
- `machine.update.recover` now reports that recovery is only available for git repositories instead
  of saying the updater is not a "Git Repo Type".

### Fixed

- External processor `stderr` output is sanitized and capped to prevent panicking tools from
  flooding the journal, and failed processor runs are recorded so broken files aren't retried on
  every restart.

## 0.4.0 (2026-12-06)

### Added

- Lighting support (`orrery-lighting`) controls WLED controllers (1D strips and 2D matrices) and
  Klipper-attached NeoPixel/DotStar/RGB LEDs from printer state, scenes, and timers, including
  `solid`, `breathe`, `blink`, `chase`, `scanner`, `rainbow`, `thermometer`, `progress`, 2D `icon`,
  `text`, `bar_graph`, `homing_axes`, `wled`, and `wled_preset` animations. The optional
  `klipper/orrery.py` extra reports live homing and display-activity events to Orrery. See
  [Lighting](docs/configuration/lighting.md).
- Orrery announces `_moonraker._tcp` over mDNS through the host's `avahi-daemon` over D-Bus when
  `[avahi]` is configured in `orrery.toml` (or imported from `[zeroconf]` in `moonraker.conf`).
  See [Avahi discovery](docs/configuration/avahi.md).
- `orrery key create <name> --role <role>` adds an API key to `orrery.toml` and prints its
  secret, `orrery key role <name> <role>` moves a key to another role, and
  `orrery key delete <name>` removes it. Each works at once, without a restart, and keeps the
  rest of `orrery.toml` and its comments as they are. `[server] config_edits = false` stops
  Orrery from editing `orrery.toml`. See [API keys](docs/configuration/access.md#api-keys).
- Orrery reports its own numbers and the printer's to Prometheus at `/metrics`: CPU time and
  memory of Orrery, its agents, and Klipper; requests and how long they took; notifications;
  temperatures, fans, and the print. It needs the `viewer` role. `[metrics] enabled = false`
  turns it off, and `printer = false` leaves the printer out. See
  [Metrics](docs/configuration/metrics.md).

### Changed

- `-c` or `--config` names Orrery's `orrery.toml`, instead of `--orrery-config`, which is gone.
  `-c` named `moonraker.conf`; `[moonraker_compat] moonraker_conf` in `orrery.toml` does that
  now, for a printer that keeps it elsewhere. A service started with `--orrery-config` or
  `-c moonraker.conf` doesn't start, and an update to this version stops at its check: change
  the option in `/etc/systemd/system/orrery.service`, or run `sudo orrery setup -c <file>`.
- The environment variables have Orrery's names: `ORRERY_DATA_PATH` for `-d`, instead of
  `MOONRAKER_DATA_PATH`, and `ORRERY_SOCKET` for `-u`, instead of `MOONRAKER_UDS_PATH`.
  `ORRERY_SOCKET` is also what agents get, as before. The socket is still
  `comms/moonraker.sock`.
- The long options have Orrery's names: `--data`, `--socket`, `--log`, and `--no-log`, instead
  of Moonraker's `--datapath`, `--unixsocket`, `--logfile`, and `--nologfile`. The short ones,
  `-d`, `-u`, `-l`, and `-n`, are the same. The installer takes `-d` or `--data` too.

### Fixed

- Requests for past jobs are answered side by side instead of one at a time, and with less
  work. Fluidd asks for the job of each file it lists, and on a test printer each of those
  requests now takes 3 ms instead of 30.
- Listing a folder of G-code files is several times faster: 0.07 s instead of 0.5 s for 750
  files on a test printer, with their metadata. Other big answers are also no longer copied
  before they're sent.
- Orrery handles Klipper's status updates with less copying: clients that subscribe to the same
  objects share one message, and temperature changes no longer wake Orrery's other tasks.
  With the network change below, an idle Orrery uses about 20% less CPU.
- Orrery reads the network interfaces only when a client asks for them and they're more than
  10 seconds old, instead of running `ip` every 10 seconds. That was about a tenth of an idle
  Orrery's CPU.
- Orrery's agents get only the notifications they use, so an idle agent no longer wakes every
  second. Each used about 150 seconds of CPU a day doing nothing; now the Spoolman agent and the
  update manager use about 10, and the GPIO agent none.
- A gcode file's 32x32 thumbnail, for lists, is made from its thumbnail with the most pixels.
  It was made from the biggest file, as in Moonraker, which can be a small, detailed picture,
  so the list showed it at its own small size.
- `orrery setup` names the `orrery.toml` it reads, which is the service's. When the service
  reads another one, given with `--config`, it says that the usual
  `printer_data/config/orrery.toml` isn't read, and how to switch to it. Before, an edit to
  the usual file, such as turning log cleanup on, seemed to be ignored.

## 0.3.0 (2026-11-27)

### New

- OctoPrint's API, with `[octoprint_compat]`, as in Moonraker: PrusaSlicer, OrcaSlicer, and
  Cura's OctoPrint plugin can upload and print again. It says it's Orrery, and reports no
  webcam. See [OctoPrint's API](docs/configuration/octoprint.md).
- Cura's UFP files can be uploaded, or copied into the gcodes folder, and printed, with their
  picture as the thumbnail. A UFP file stays as it was, under its own name, where Moonraker
  turns it into a gcode file. A program can read other formats too, with `[reader.<name>]` in
  `orrery.toml`. See [Readers](docs/configuration/readers.md).
- A sliced 3MF file, as OrcaSlicer and BambuStudio export a plate, `cube.gcode.3mf`, can be
  printed, with the plate's pictures as its thumbnails. Moonraker can't print one. Fluidd has no
  Print button for it yet; see [Built-in readers](docs/configuration/readers.md#built-in-readers).
- PrusaSlicer's binary gcode, `cube.bgcode`, can be printed, with its thumbnails and metadata.
  Moonraker can't print it. Fluidd has no Print button for it yet; see
  [Built-in readers](docs/configuration/readers.md#built-in-readers).
- Each file in metadata and change announcements, and in listings that ask with
  `file_info: true`, has a `file_info` block: whether Orrery prints it, its format, and what a
  download gives, with a URL for each, thumbnails included. History and the job queue have a
  `file_info` map, with each file they name once. Clients written for Moonraker ignore it; it's
  for clients to use instead of going by the file's extension.
- `server.info` lists the API's [capabilities](docs/capabilities.md), including the file formats
  this printer reads, so a client can check what Orrery does instead of comparing versions.
- `orrery setup` can remove old logs, with `[setup] log_cleanup = true` in `orrery.toml` or
  `setup --log-cleanup`. Once a day, the printer's user then removes the files in
  `~/printer_data/logs` that nothing has written, read, or renamed for 14 days, whichever
  program wrote them. It's off by default; see
  [Removing old logs](docs/install.md#removing-old-logs).

### Fixed

- Mobileraker shows the printer's cameras again. It uses Moonraker's webcam API only from
  Moonraker v0.8.0, and it couldn't read Orrery's version, so Orrery now tells it v0.9.0.
  `[moonraker_compat] override_version` sets the version for every client; see
  [Moonraker compatibility](docs/configuration/moonraker-compat.md).
- A macro's `CLEAR_ACTIVE_SPOOL`, as Moonraker's docs write it, clears the active spool again.
  It sends `spool_id=None`, which Orrery refused.
- Fluidd no longer shows "Spoolman server not available" when it connects while Orrery is
  starting. A Spoolman request waits up to a few seconds for the first connection to
  Spoolman.
- A request to an agent that's still starting, such as Spoolman's or the update manager's
  just after Orrery starts, waits up to 10 seconds for the agent, instead of failing with
  "Agent spoolman not connected" or "Not Found".
- An agent's answer that comes just before it disconnects is no longer lost: the call that
  waits for it gets the answer, not "Client Socket Disconnected".
- `orrery setup --check` no longer reports the polkit rule as missing when it's run without
  `sudo` and can't read it. It also asks the running Orrery what polkit allows it, such as
  restarting services and shutting down, which a check without `sudo` can see. Each line starts
  with what it found: `ok`, `update` for what `sudo orrery setup` would change, `unknown`, or
  `note`.

## 0.2.0 (2026-11-25)

### New

- Buttons on the printer computer's own GPIO lines, with `[button.<name>]` in `orrery.toml`.
  A button runs actions when it's pressed, released, clicked, or held. A `[button]` from
  `moonraker.conf` works when its template is a single `call_method`; see
  [Buttons](https://github.com/ressu/orrery/blob/main/docs/configuration/buttons.md).
- Actions: named steps, `[action.<name>]` in `orrery.toml`, that buttons, Klipper's macros
  (`action_call_remote_method("run_action", action="…")`), and clients run, each with the role
  it needs. Built in: `shutdown`, `reboot`, `emergency_stop`, `job_queue_pause`,
  `job_queue_start`, and `spoolman.set_active_spool`; see
  [Actions](https://github.com/ressu/orrery/blob/main/docs/configuration/actions.md).
- The update manager has a new entry type, `archive`, for programs released as an archive of
  files, such as aldis. It installs every file of the release, removes the files a new release
  drops, and keeps the old ones for a rollback. Set it up in `orrery.toml`; see
  [the update manager](https://github.com/ressu/orrery/blob/main/docs/configuration/update-manager.md#archive-entries).
- The Services page lists the service of each update manager entry, so it doesn't need a line
  in `moonraker.asvc`. `managed_services` can name a service that runs with
  `systemctl --user`, as `user/<name>`.
- Updating Orrery installs every file of the release, so a release can bring a new program,
  such as `orrery-gpio`, and removes the files a release drops. A rollback removes the files
  the older version doesn't have.
- An update manager entry can install what it describes: with `install = true`, or a command
  to run after the release is in place, the first update installs it, so adding the entry and
  pressing update is the whole install. `upgrade` names a command each later update runs. A
  command that fails leaves the files in place, and the next update runs it again. See
  [installing with the update manager](https://github.com/ressu/orrery/blob/main/docs/configuration/update-manager.md#installing-with-the-update-manager).
- `preflight` can be a shell line, such as `"tool --check"`, which runs the new version's
  programs.
- An `executable` or `archive` entry's release file defaults to `<entry>-{arch}`, with the
  archive's `format` after it, and `asset` names another one.

### Fixed

- The `orrery` update entry offers the newest release when `~/orrery` has no
  `release_info.json`, instead of marking the install invalid.
- The `orrery` update entry no longer warns "orrery put v0.1.1 in place, but runs v0.1.2"
  after orrery is installed again over an older install's database. The warning now compares
  the programs in `~/orrery` with the orrery that runs.

## 0.1.2 (2026-11-22)

### New

- A one-line installer: `curl -fsSL https://github.com/ressu/orrery/releases/latest/download/install.sh | sh -s -- --import --migrate`
  installs orrery in `~/orrery`, imports Moonraker's data, and switches the printer to orrery.
  Without `--import` and `--migrate`, it asks. It checks the download's checksum, stops if
  the printer is printing, and stops if orrery is already installed. See the README's
  Installing section.

### Changed

- With Moonraker compatibility on, `sudo orrery setup` makes `moonraker.service` another name
  for orrery's service by default, so services that start Moonraker start orrery.
  `--migrate` now moves Moonraker's own service file aside for that, as `--force` does.
- To keep Moonraker's service file, as when you try orrery beside Moonraker, run setup with
  `--no-alias-moonraker`, or set `service_alias = false` under `[moonraker_compat]` in
  `orrery.toml`. Later runs of setup keep the choice.

### Fixed

- `sudo orrery setup` no longer restarts orrery without `--start`. When orrery runs and its
  service has to restart to take or give up the name `moonraker.service`, setup leaves it as it
  is, and tells you to run it again with `--start`. It also no longer says orrery runs the old
  service file right after restarting it.

## 0.1.1 (2026-11-22)

### New

- `sudo orrery setup --alias-moonraker` makes `moonraker.service` another name for orrery's
  service. Services that start or wait for Moonraker, such as aldis, then get orrery, and no
  longer start Moonraker and stop orrery. If Moonraker's own service file is in the way,
  setup changes nothing unless you add `--force`. `--force` disables Moonraker and moves its
  file aside, and `sudo orrery setup --remove` puts it back.

## 0.1.0 (2026-11-22)

First release.
