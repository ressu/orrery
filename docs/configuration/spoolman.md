# Spoolman

[Spoolman](https://github.com/Donkie/Spoolman) tracks your filament spools. Orrery connects to it as Moonraker does, so Fluidd's and Mainsail's Spoolman panels work as before.

## Turning it on

Set your Spoolman server's address under `[spoolman]` in `orrery.toml`:

```toml
[spoolman]
server = "http://192.168.1.20:7912"
```

Without `server`, Spoolman is off.

| Option | Default | What it does |
|---|---|---|
| `server` | required | Address of the Spoolman server |
| `sync_rate` | `5` | How often Orrery reports filament used, in seconds |

## How it runs

Orrery's Spoolman support runs as a separate program, `orrery-spoolman`, in the same folder as Orrery. Orrery starts it when `[spoolman]` has a `server`. If the program is missing, Orrery adds a warning that Fluidd and Mainsail show.

`orrery-spoolman` starts without an active spool, even after an import. Pick the active spool again in Fluidd or Mainsail, or run `SET_ACTIVE_SPOOL`.

To change how `orrery-spoolman` runs, add an `[agent.spoolman]` table in `orrery.toml`:

```toml
[agent.spoolman]
command = "~/bin/orrery-spoolman"
```

With `command = false`, you start `orrery-spoolman` yourself. To run it as a systemd service, see [Agents](agents.md#systemd-starts-it).
