# Command-line reference

The `orrery` binary runs the API server by default, and its subcommands manage keys, users,
updates, and system setup. `orrery-import` copies data from a Moonraker database.

## Global options

You rarely need these options because the defaults match a standard `~/printer_data` layout.

| Option | Environment variable | Default | What it sets |
|---|---|---|---|
| `-d`, `--data <folder>` | `ORRERY_DATA_PATH` | `~/printer_data` | The printer's data folder |
| `-c`, `--config <file>` | `ORRERY_CONFIG` | `config/orrery.toml` in the data folder | Orrery's config file. Orrery stops if a named `-c` file is missing |
| `-l`, `--log <file>` | none | `logs/orrery.log` in the data folder | The log file |
| `-n`, `--no-log` | none | off | Log only to the terminal |
| `-u`, `--socket <file>` | `ORRERY_SOCKET` | `comms/moonraker.sock` in the data folder | The unix socket for local tools and agents |
| `-v`, `--verbose` | none | off | More detail in the log |

When you pass `-d` or `--config` to `sudo ~/orrery/orrery setup`, setup writes them into
`orrery.service`. Without them, setup keeps the flags the service already has.

## Managing API keys

These commands talk to the running `orrery` over its unix socket:

| Command | What it does |
|---|---|
| `orrery key list` | Lists configured keys and their roles |
| `orrery key show <name>` | Prints the secret for `<name>` |
| `orrery key rotate <name>` | Replaces `<name>`'s secret with a new one and prints it |
| `orrery key create <name> --role <role>` | Adds `<name>` under `[authorization.keys]` in `orrery.toml` and prints its secret |
| `orrery key role <name> <role>` | Moves `<name>` to `<role>` in `orrery.toml` while keeping its secret |
| `orrery key delete <name>` | Removes `<name>` from `orrery.toml` and deletes its secret |

`<role>` is `viewer`, `operator`, or `admin`. If you edit `orrery.toml` by hand, restart Orrery
before running `create`, `role`, or `delete`: Orrery refuses to edit a file that changed since
startup. Setting `config_edits = false` in `[server]` disables `create`, `role`, and `delete`
while keeping `list`, `show`, and `rotate` working.

## Managing users

These commands talk to the running `orrery` over its unix socket:

| Command | What it does |
|---|---|
| `orrery user list` | Lists users and their roles from `[authorization.users]` |
| `orrery user add <name>` | Adds a user and prompts for a password |
| `orrery user password <name>` | Sets `<name>`'s password and ends their active sessions |
| `orrery user delete <name>` | Deletes `<name>` and ends their active sessions |

## System setup

Run `orrery setup` with `sudo` to install or update `orrery.service`, the `orrery-admin` group,
and polkit rules.

| Flag | What it does |
|---|---|
| `--check` | Reports what is installed without changing anything (runs without `sudo`) |
| `--remove` | Stops and disables `orrery.service`, removes the unit, polkit rule, and group, and restores `moonraker.service` if moved |
| `--strict` | Restricts service control to `moonraker.asvc`, Klipper, Orrery, and agent units |
| `--disable-moonraker` | Stops and disables `moonraker.service` |
| `--start` | Enables and starts `orrery.service`, or restarts it if already running |
| `--migrate` | Switches from Moonraker to Orrery (`--disable-moonraker`, `--start`, and `--force`) |
| `--alias-moonraker` | Makes `moonraker.service` an alias for `orrery.service` |
| `--no-alias-moonraker` | Keeps `moonraker.service` separate, such as when testing Orrery next to Moonraker |
| `--log-cleanup` | Enables daily cleanup of files in `logs/` untouched for 14 days |
| `--no-log-cleanup` | Disables daily log cleanup |
| `--klipper-plugin` | Links `klipper/orrery.py` into Klipper's `klippy/extras` folder (on by default when `[lighting]` is configured) |
| `--no-klipper-plugin` | Leaves `klipper/orrery.py` unlinked and removes any existing link |
| `--force` | Moves Moonraker's unit file to `moonraker.service.orrery-saved` so `moonraker.service` can alias `orrery.service` |

## Updates and preflight

| Command | What it does |
|---|---|
| `orrery preflight` | Checks that the config parses and the database opens without starting the server |
| `orrery self-update` | Updates Orrery to the latest GitHub release (`--force` reinstalls or overrides a development build; `--version <version>` and `--repo <owner/name>` override the target) |
| `orrery rollback` | Restores the previous binaries from `~/orrery/.previous/` |

If a new version fails to start, run `~/orrery/.previous/orrery rollback`.

## Importing Moonraker data

`orrery-import` copies Moonraker's settings, webcams, print history, job queue, API key, and
users from `moonraker-sql.db` into Orrery's database while both services are stopped:

```bash
~/orrery/orrery-import --dry-run ~/printer_data/database/moonraker-sql.db
~/orrery/orrery-import ~/printer_data/database/moonraker-sql.db
```

Pass `--replace` to clear data from earlier imports before importing again, or `-d <folder>` if
the data folder isn't `~/printer_data`.
