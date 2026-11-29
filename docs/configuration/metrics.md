# Metrics

Orrery reports its own numbers and the printer's to [Prometheus](https://prometheus.io) at
`/metrics`. It's on unless you turn it off, and it costs almost nothing when nothing reads it.

```toml
[metrics]
enabled = true
printer = true
```

| Option | Default | What it does |
|---|---|---|
| `enabled` | `true` | `false` turns off `/metrics`, and Orrery stops counting requests |
| `printer` | `true` | `false` leaves out the printer's temperatures, fans, and print |

## What Orrery reports

| Metric | What it is |
|---|---|
| `orrery_process_cpu_seconds_total`, `orrery_process_resident_memory_bytes`, `orrery_process_private_memory_bytes`, `orrery_process_threads`, `orrery_process_context_switches_total` | CPU time, memory, threads, and context switches of Orrery, each agent it started, and Klipper. The label `process` is `orrery`, `klippy`, or the agent's name |
| `orrery_requests_total`, `orrery_request_duration_seconds` | Requests answered, and how long they took, by `endpoint`, `method`, and `transport` (`http` or `websocket`). The count also has the status, `code`. An endpoint Orrery doesn't have is `other` |
| `orrery_connections` | Websocket and socket connections, frontends and agents apart (`kind`) |
| `orrery_notifications_total`, `orrery_notification_messages_total`, `orrery_notification_bytes_total` | Notifications sent, by `name`, and the messages and bytes they took, frontends and agents apart |
| `orrery_metadata_read_duration_seconds` | Time to read a file's metadata and thumbnails |
| `orrery_database_commit_duration_seconds` | Time to write to the database |
| `orrery_klippy_state` | Klipper's state: `1` for the current one |

With `printer = true`, from Klipper:

| Metric | What it is |
|---|---|
| `klipper_temperature_celsius`, `klipper_target_temperature_celsius`, `klipper_heater_power_ratio` | Each heater's and sensor's temperature, target, and power from 0 to 1. The label `object` is Klipper's name, such as `extruder` or `temperature_sensor chamber` |
| `klipper_fan_speed_ratio` | The part fan's speed, and each temperature fan's, from 0 to 1 |
| `klipper_print_state` | The print's state: `1` for the current one |
| `klipper_print_duration_seconds`, `klipper_print_total_duration_seconds`, `klipper_print_filament_used_mm` | The current or last job's printing time, time since it started, and filament used |
| `klipper_print_progress_ratio` | How far the file has been read, from 0 to 1 |
| `klipper_print_layer`, `klipper_print_layers` | The layer printing now, and the job's layers, when the slicer gives them |

The host's CPU, memory, disks, and network aren't in it: use
[node_exporter](https://github.com/prometheus/node_exporter) for those.

## Scraping

`/metrics` needs the `viewer` role. Give Prometheus a key of its own:

```toml
[authorization.keys]
viewer = ["prometheus"]
```

Restart Orrery, then copy the key's secret, from `~/orrery/orrery key show prometheus`, to a
file on the Prometheus host, such as `/etc/prometheus/orrery.key`. Prometheus 2.55 or later sends
it in a header:

```yaml
scrape_configs:
  - job_name: orrery
    static_configs:
      - targets: ["printer.local:7125"]
    http_headers:
      X-Api-Key:
        files: [/etc/prometheus/orrery.key]
```

A Prometheus host on a network with the `viewer` role needs no key. See
[Access and logins](access.md).

If a reverse proxy sits in front of Orrery and forwards only some paths, it must forward
`/metrics` too.

## Grafana dashboards

Two example dashboards, for Grafana 12:

- [`orrery-overview.json`](grafana/orrery-overview.json), **Orrery / Overview:** Orrery's own
  cost on each printer, side by side: CPU against Moonraker's idle 1%, wakeups and memory by
  process, requests by endpoint, notifications, and metadata and database times.
- [`orrery-printer.json`](grafana/orrery-printer.json), **Orrery / Printer:** one printer: its
  state, the job's progress, temperatures, heater power, fans, and Orrery's CPU, memory, and
  requests.

Import them from **Dashboards > New > Import**, or provision them from files. They ask for a
Prometheus data source, then the job and the printer, from the `job` and `instance` labels, so
any scrape config works. Each links to the other through the `orrery` tag.

Both also have a **Host** link to the printer's computer on node-exporter's **Node Exporter /
Nodes** dashboard, with the same time range. It works only when node_exporter's `instance` label
is the same as Orrery's, for example when both are scraped through the same host and port.
