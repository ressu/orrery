# Agents

An agent is a program that adds features to Orrery. It connects to Orrery's unix socket
(`~/printer_data/comms/moonraker.sock`) and registers methods that clients can call. Orrery's
buttons, lighting, Spoolman support, and update manager are built-in agents.

Each agent has an `[agent.<name>]` table in `orrery.toml`. `<name>` may use letters, digits,
`_`, and `-`. A configured agent connects over the unix socket, or from anywhere using its API
key.

To write an agent, see [the plugin interface](../design/2026-11-15-plugin-interface.md). For an
agent in Rust, use the `orrery-agent` crate.

## Starting an agent

Orrery can start the agent, systemd can start it, or you can start it yourself.

### Orrery starts it

Name the program in `command`:

```toml
[agent.hello]
command = ["python3", "/home/pi/hello_agent.py"]
```

`command` is a program path or a list of the program and its arguments. Orrery runs it in
`~/printer_data` and sets two environment variables:

- `ORRERY_SOCKET`: path to the unix socket.
- `ORRERY_AGENT`: the agent's name.

The agent's output goes to Orrery's log. If the agent exits, Orrery restarts it after a backoff
that grows from 1 second to 1 minute. When Orrery stops, it stops the agent.

The agent must connect from that process or from a child process it started.

### systemd starts it

To run the agent as a systemd service, name its unit:

```toml
[agent.spoolman]
systemd_unit = "orrery-spoolman.service"
systemd_scope = "user"
```

`systemd_scope` is `system` (default) or `user` (for a unit in `~/.config/systemd/user`). User
units need lingering enabled so they run when nobody is logged in; `sudo orrery setup` enables
lingering for Orrery's user.

With `systemd_unit`:

- Orrery starts the unit if it isn't running, and leaves it running when Orrery stops.
- The unit's own `Restart=` setting restarts the agent if it exits.
- Only a process in that unit can connect as the agent.
- Fluidd's service list shows the unit with a restart button. User units appear as
  `user/<unit>`, such as `user/orrery-spoolman`.

An agent can set `command` or `systemd_unit`, not both.

### You start it

Leave out both `command` and `systemd_unit`. For a built-in agent, set `command = false`, then
start the agent after Orrery as the same user:

```bash
orrery-spoolman ~/printer_data/comms/moonraker.sock
```

Without a socket argument, Orrery's agents check `$ORRERY_SOCKET` and then
`~/printer_data/comms/moonraker.sock`. They reconnect automatically when Orrery restarts.

## `[agent.<name>]` options

| Option | Default | What it does |
|---|---|---|
| `command` | none | Program Orrery starts, a list of program and arguments, or `false` |
| `systemd_unit` | none | Systemd unit that runs the agent |
| `systemd_scope` | `system` | `system` or `user`: where `systemd_unit` lives |
| `user` | none | Unix user name or ID. Only that user's processes can connect as the agent |
| `role` | `agent` | What the agent may do itself: `agent`, `operator`, or `admin`. `agent` is `viewer` plus the agent's own methods |
| `call_role` | `operator` | Role a client needs to call the agent's methods |
| `call_roles` | none | Per-method role overrides, such as `status = "viewer"` |
| `component` | none | Name that `server.info` lists among Moonraker's components |
| `history_fields` | none | Fields the agent adds to each job in print history |
| `maps` | none | Moonraker method and notification names that the agent answers to |

## Agent actions

Define actions that call an agent's methods under `[agent.<name>.action.<action_name>]`:

```toml
[agent.power.action.printer_toggle]
method = "post_device"
params = { device = "printer", action = "toggle" }
```

| Option | Default | What it does |
|---|---|---|
| `method` | none | Agent method name to call, such as `post_device` |
| `params` | none | Arguments passed to `method` |
| `gcode` | none | G-code to run instead of `method` |
| `role` | `operator` | Role a caller needs to run the action: `viewer`, `operator`, or `admin` |

An action sets `method` or `gcode`, not both. Call it by `<name>.<action_name>` (for example,
`power.printer_toggle`). See [Actions](actions.md) for details.

## Answering under Moonraker's names

Clients call an agent's methods as `agent.<name>.<method>`. Because frontends like Fluidd and
Mainsail expect Moonraker names, `maps` lets an agent answer under Moonraker's names:

```toml
[agent.spoolman]
component = "spoolman"
history_fields = ["spool_ids"]

[agent.spoolman.maps]
"server.spoolman" = "agent.spoolman"
"notify_active_spool_set" = "agent.spoolman.active_spool_set"
"notify_spoolman_status_changed" = "agent.spoolman.spoolman_status_changed"
```

- A method prefix maps to the agent's methods: `"server.spoolman" = "agent.spoolman"` routes
  `server.spoolman.get_spool_id` to `agent.spoolman.get_spool_id`.
- A name starting with `notify_` maps to one of the agent's events, which Orrery forwards to
  clients as that Moonraker notification.
- Names starting with `agent.` or `orrery.` can't be mapped.

## Built-in agents

Orrery sets up four built-in agents automatically when their sections are configured:

| Agent | Program | Turned on by | Page |
|---|---|---|---|
| `gpio` | `orrery-gpio` | Any `[button.<name>]` section | [Buttons](buttons.md) |
| `lighting` | `orrery-lighting` | `[lighting]` or any `[lighting.<name>]` | [Lighting](lighting.md) |
| `spoolman` | `orrery-spoolman` | `[spoolman]` with a `server` | [Spoolman](spoolman.md) |
| `update_manager` | `orrery-updater` | `[update_manager]` or any `[update_manager.<name>]` | [The update manager](update-manager.md) |

Orrery starts built-in agents from its own program folder, such as `~/orrery`. Add
`[agent.gpio]`, `[agent.lighting]`, `[agent.spoolman]`, or `[agent.update_manager]` to override
individual options while keeping the rest of the built-in setup.
