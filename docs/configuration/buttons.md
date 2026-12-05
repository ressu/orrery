# Buttons

A button on one of the printer computer's GPIO lines runs [actions](actions.md) when it's
pressed, released, clicked, or held.

```toml
[button.power]
pin = "^gpiochip0/gpio23"
on_click = ["power.printer_toggle"]
on_long_press = ["save_state", "shutdown"]
long_press_time = "2s"
```

| Option | Default | What it does |
|---|---|---|
| `pin` | required | GPIO line: `^` for pull-up or `~` for pull-down, `!` to invert, optional `gpiochipN/` (default `gpiochip0`), then `gpioN` |
| `debounce_period` | `"50ms"` | How long the line must stay steady before a change counts (at least `"10ms"`; accepts duration strings like `"50ms"`, `"0.05s"`, or numeric seconds) |
| `minimum_event_time` | `"0ms"` | Duration after the previous change during which another change is ignored |
| `on_press` | none | Actions to run when the button goes down |
| `on_release` | none | Actions to run when the button comes up |
| `on_click` | none | Actions to run when the button comes up before `long_press_time` |
| `on_long_press` | none | Actions to run once the button is held for `long_press_time` |
| `long_press_time` | `"1s"` | Duration that makes a press long (accepts `"1s"`, `"1500ms"`, or numeric seconds) |

A press is a click or a long press, never both. `on_long_press` runs while the button is still
held so you know when to let go.

Each list runs in order and stops at the first action that fails. A button runs one event at a
time, and the next waits until the previous list finishes. Each event that runs a list is sent
to clients as `notify_button_event` with the button's name and event (`press`, `release`,
`click`, or `long_press`).

For legacy `[button <name>]` Jinja templates in `moonraker.conf`, see [Moonraker
compatibility](moonraker-compat.md#button-template-conversion).

## How it runs

Orrery's buttons run in a separate program, `orrery-gpio`, in the same folder as Orrery. Orrery
starts it when any `[button.<name>]` is configured. The program needs read and write access to
`/dev/gpiochipN`; a line it can't open logs a warning while the other buttons keep working.

To change how `orrery-gpio` runs, add an `[agent.gpio]` table; see [Agents](agents.md).
