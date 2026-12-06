# Metrics

Orrery exposes its own and the printer's metrics to [Prometheus](https://prometheus.io) at
`/metrics`. It's on by default and has negligible overhead when nothing scrapes it.

```toml
[metrics]
enabled = true
printer = true
```

| Option | Default | What it does |
|---|---|---|
| `enabled` | `true` | `false` disables `/metrics` and stops counting requests |
| `printer` | `true` | `false` omits the printer's temperatures, fans, and print metrics |

For Prometheus scrape configuration and Grafana dashboards, see [Prometheus and
Grafana](../operations.md#prometheus-and-grafana).

## Orrery metrics

| Metric | What it measures |
|---|---|
| `orrery_build_info` | Running binary's `version`, `release` (`true`/`false`), and `target` (`1`) |
| `orrery_process_cpu_seconds_total` | CPU time of Orrery, each started agent, and Klipper (`process` label) |
| `orrery_process_resident_memory_bytes` | Resident memory by `process` |
| `orrery_process_private_memory_bytes` | Private memory by `process` |
| `orrery_process_threads` | Thread count by `process` |
| `orrery_process_context_switches_total` | Context switches by `process` |
| `orrery_requests_total` | Requests answered by `endpoint`, `method`, `transport`, and `code` (unknown endpoints use `other`) |
| `orrery_request_duration_seconds` | Request latency by `endpoint`, `method`, and `transport` (`http` or `websocket`) |
| `orrery_connections` | Active websocket and unix socket connections (`kind` separates frontends and agents) |
| `orrery_notifications_total` | Notifications sent by `name` |
| `orrery_notification_messages_total` | Notification messages sent, separating frontends and agents |
| `orrery_notification_bytes_total` | Notification bytes sent, separating frontends and agents |
| `orrery_metadata_read_duration_seconds` | Time spent reading file metadata and thumbnails |
| `orrery_database_commit_duration_seconds` | Time spent committing to the database |
| `orrery_klippy_state` | Klipper's state (`1` for the current state) |

## Printer metrics

Included when `printer = true`:

| Metric | What it measures |
|---|---|
| `klipper_temperature_celsius` | Current temperature for each heater and sensor (`object` label, such as `extruder`) |
| `klipper_target_temperature_celsius` | Target temperature for each heater (`object` label) |
| `klipper_heater_power_ratio` | Heater power from `0` to `1` (`object` label) |
| `klipper_fan_speed_ratio` | Part fan and temperature fan speeds from `0` to `1` |
| `klipper_print_state` | Print state (`1` for the current state) |
| `klipper_print_duration_seconds` | Current or last job's printing time |
| `klipper_print_total_duration_seconds` | Current or last job's total time since start |
| `klipper_print_filament_used_mm` | Filament used in the current or last job |
| `klipper_print_progress_ratio` | File progress from `0` to `1` |
| `klipper_print_layer` | Current layer being printed |
| `klipper_print_layers` | Total layers in the job, when provided by the slicer |

Host CPU, memory, disk, and network metrics aren't included; run
[node_exporter](https://github.com/prometheus/node_exporter) for those.
