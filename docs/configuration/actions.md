# Actions

An action is a named step that a button, a Klipper macro, or a client can run: a call to one of
Orrery's methods, a call to an agent's method, or G-code.

```toml
[action.save_state]
gcode = "SAVE_VARIABLE VARIABLE=power_loss VALUE=1"

[action.lights_off]
method = "printer.gcode.script"
params = { script = "SET_PIN PIN=lights VALUE=0" }

[agent.power.action.printer_toggle]
method = "post_device"
params = { device = "printer", action = "toggle" }
```

| Option | Default | What it does |
|---|---|---|
| `method` | none | Method to call. In an agent's table, one of that agent's own methods, such as `post_device` |
| `params` | none | Arguments for the method |
| `gcode` | none | G-code to run instead of `method` |
| `role` | `operator` | Role a caller needs to run the action: `viewer`, `operator`, or `admin` |

An action has `method` or `gcode`, not both.

## Names

`[action.<name>]` is one of Orrery's actions, and `[agent.<agent>.action.<name>]` is an agent's.
Call them by their short names (`save_state` and `power.printer_toggle`), or by their full table
path (`action.save_state` or `agent.power.action.printer_toggle`).

An agent's actions live inside its `[agent.<name>]` table, so the agent must have an
`[agent.<name>]` table to define any. Orrery checks its own actions at startup and skips any
whose method doesn't exist with a warning. It checks an agent's actions when the agent connects.

## Built-in actions

| Action | What it calls |
|---|---|
| `shutdown` | `machine.shutdown` |
| `reboot` | `machine.reboot` |
| `emergency_stop` | `printer.emergency_stop` |
| `job_queue_pause` | `server.job_queue.pause` |
| `job_queue_start` | `server.job_queue.start` |
| `spoolman.set_active_spool` | Spoolman agent's `post_spool_id`, when [Spoolman](spoolman.md) is on |

A table of the same name replaces a built-in action. For example, to let only admins reboot:

```toml
[action.reboot]
method = "machine.reboot"
role = "admin"
```

## Roles

Running an action checks two permissions:

1. The caller needs the action's `role`.
2. Each call the action makes is checked against the caller's own role. An `operator` can run
   `shutdown`, but `machine.shutdown` requires `admin`, so the call is refused.

Klipper macros run actions as `operator` because Orrery can't tell who sent the G-code.

## Running an action

A client or an agent calls `server.actions.run` with the action's name and arguments:

```json
{"method": "server.actions.run", "params": {"action": "spoolman.set_active_spool", "spool_id": 3}}
```

A Klipper macro calls the `run_action` remote method:

```ini
[gcode_macro SET_ACTIVE_SPOOL]
gcode:
  {% set id = params.ID %}
  {action_call_remote_method("run_action", action="spoolman.set_active_spool", spool_id=id)}
```

The caller's arguments merge with the action's `params`. A caller can't override an argument set
in `params`, and a `gcode` action takes no arguments. Method arguments convert as usual, so
`spool_id` can be `"3"` or `3`.

## Moonraker's remote methods

Macros written for Moonraker call its remote methods, such as
`action_call_remote_method("shutdown_machine")`. Orrery maps them to actions:

| Remote method | Action |
|---|---|
| `shutdown_machine` | `shutdown` |
| `reboot_machine` | `reboot` |
| `spoolman_set_active_spool` | `spoolman.set_active_spool` |
| `pause_job_queue` | `job_queue_pause` |
| `start_job_queue` | `job_queue_start` |

Klipper's connection has the `operator` role, and power operations require `admin` by default.
With `power_operations_as_admin = true`, Klipper macros can run `shutdown_machine` and
`reboot_machine` while Klipper stays at `operator`. `run_action` with `shutdown` doesn't
escalate permissions. `register_remote_methods` and `power_operations_as_admin` in
[`[moonraker_compat]`](moonraker-compat.md#moonraker_compat) control this behaviour.
