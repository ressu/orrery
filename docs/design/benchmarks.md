# Benchmarks and resource tracking

This document tracks Orrery's CPU, memory, latency, and binary size over time. The goal is not to claim "smallest" or "fastest", but to keep a shared baseline so we can spot regressions, compare fairly against Moonraker on the same hardware, and decide where engineering time is worth spending.

When adding new measurements, append a dated row or note with the host, workload, and commit or version.

## Test environments

- **`bluev2` / `pink-0`:** Raspberry Pi printers running Klipper, Fluidd, and Home Assistant. `aarch64-unknown-linux-musl` (or `armv7` where noted).
- **Desktop (`i5-12400F`):** Intel Core i5-12400F, ext4 on NVMe; used for `spikes/datastore` and `just bench-listing` (`x86_64-unknown-linux-musl`).

---

## 1. Idle CPU & wakeups

### Same-printer A/B comparison (2026-11-20)

Measured on the same printer with one Fluidd tab, `aldis`, and Home Assistant connected. Moonraker ran with Spoolman enabled; Orrery ran with `orrery-spoolman`.

| Stack | Samples | CPU | RSS | PSS | Threads |
|---|---|---:|---:|---:|---:|
| Moonraker (with Spoolman) | 3 × 2 min | 3.9–4.0% | 60.3 MB | 51.5 MB | 11 |
| `orrery` | 4 samples | 3.7–3.9% | 27.5–29.4 MB | 27.5–29.4 MB | 6 |
| `orrery-spoolman` | 4 samples | 0.2% | 4.6 MB | 4.6 MB | 1 |
| **Orrery combined** | — | **~4.0%** | **~32.5 MB** | **~32.5 MB** | **7** |

### Long-running live baseline (`pink-0`, 2026-11-23, 23.7 h)

| Process | CPU time (23.7 h) | Avg core % | RSS | Private + binary pages | Threads |
|---|---:|---:|---:|---|---:|
| `orrery` | 1132 s | 1.3% | 12.5 MB | 5.0 MB private + 7.5 MB binary | 6 |
| `orrery-spoolman` | 200 s | 0.23% | 5.1 MB | 0.6 MB private | — |
| `orrery-updater` | 180 s | 0.21% | 5.7 MB | 0.7 MB private | — |

### Service polling elimination (`bluev2`, 2026-11-19)

- Polling 5 services with `systemctl` cost ~55 ms CPU per run (~2.7% of a core).
- Replaced by `orrery-dbus`, eliminating the periodic fork/exec cost.

### Idle CPU & wakeup optimization series (2026-11-28 – 2026-11-29)

Measured with `scripts/idle-cost.sh` (reads `/proc/<pid>/task/*/schedstat` a minute apart) and `perf record --call-graph dwarf` on `[profile.profiling]`. See [2026-11-28-performance-and-metrics.md](2026-11-28-performance-and-metrics.md) for details.

#### `orrery` idle CPU

| Date | Host & workload | CPU ms/min | Core % | Wakeups/min | RSS | Notes |
|---|---|---:|---:|---:|---:|---|
| 2026-11-28 | `pink-0` (initial `idle-cost.sh`) | 704 | 1.17% | 1620–2280 (27–38/s) | — | Before idle CPU fixes |
| 2026-11-28 | `bluev2` (initial `idle-cost.sh`) | 770 | 1.28% | 1620–2280 (27–38/s) | — | Before idle CPU fixes |
| 2026-11-28 | `bluev2` (4 frontends, local proxy) | 676 | 1.13% | 1728 | — | `perf` baseline |
| 2026-11-28 | `bluev2` (4 frontends, 12 msg/s) | **538** | **0.90%** | **1294** | — | After on-demand `ip` + status/PrintStats fixes; below Moonraker's ~1% reference |
| 2026-11-29 | `pink-0` | 707.3 | 1.18% | 1542 | 11.9 MB | Live baseline after metrics + agent filtering |

#### `perf` CPU breakdown on `bluev2` (4 frontends, 2026-11-28)

| Share (before) | What | Status |
|---:|---|---|
| 25% | `sendto` to frontends (loopback TCP runs receiver in sender call) | Unavoidable (Moonraker message rate) |
| 15% | Klipper status updates: merging, cloning, serializing per subscriber | Reduced: shared serialized update per subscriber group, moved into cache |
| 12% | `ip -json -det address` every 10 s (fork/exec/exit) | Fixed: on-demand with 10 s TTL |
| 10% | musl `malloc`/`free` inside the rows above | Kept musl allocator; after fixes `malloc`/`free`/`realloc` is 12.7% + `mmap`/`munmap` is 4.5% |
| 6% | Once-a-second `proc_stats` sample | Unavoidable (`notify_proc_stat_update`) |
| 6% | Tokio scheduler (`futex`, `epoll`) | Minor |
| 4% | Klipper status events waking ~6 idle tasks | Fixed: `PrintStats` filtering |

#### Agent idle baselines on `pink-0` (before/after `orrery.agent.set_notifications`)

| Agent | Before (ms/min) | After (ms/min) | Wakeups/min (after) | RSS (2026-11-29) |
|---|---:|---:|---:|---:|
| `orrery-spoolman` | 130 | **8.1** | 50 | 4.8 MB |
| `orrery-updater` | 113 | **7.1** | 4 | 5.2 MB |
| `orrery-gpio` | 98 | **0.0** | 0 | 1.9 MB (0.2 MB private, 2026-12-06) |
| `orrery-lighting` (`bluev2`, 2026-12-06) | — | **~0.13% core** | 245.8 ctx sw/min | 4.07 MB (0.33 MB private) |

### Live Prometheus snapshot (`bluev2` & `pink-0`, 2026-12-06, idle)

Queried from Prometheus (`orrery_process_*` metrics):

| Host | Process | CPU % | Context switches/min | RSS | Private (`RssAnon`) | Threads |
|---|---|---:|---:|---:|---:|---:|
| `pink-0` | `orrery` | 1.015% | 1022.4 | 13.91 MB | 5.93 MB | 6 |
| `pink-0` | `gpio` (`orrery-gpio`) | 0.000% | 0.0 | 1.90 MB | 0.20 MB | 1 |
| `pink-0` | `spoolman` (`orrery-spoolman`) | 0.011% | 51.8 | 5.08 MB | 0.62 MB | 1 |
| `pink-0` | `update_manager` (`orrery-updater`) | 0.015% | 5.3 | 5.24 MB | 0.61 MB | 1 |
| `bluev2` | `orrery` | 1.185% | 1894.0 | 16.67 MB | 8.19 MB | 9 |
| `bluev2` | `lighting` (`orrery-lighting`) | 0.133% | 245.8 | 4.07 MB | 0.33 MB | 1 |
| `bluev2` | `spoolman` (`orrery-spoolman`) | 0.007% | 51.8 | 4.78 MB | 0.61 MB | 1 |
| `bluev2` | `update_manager` (`orrery-updater`) | 0.011% | 4.0 | 5.03 MB | 0.66 MB | 1 |

---

## 2. Memory footprint

### Resident & private memory (`orrery` vs Moonraker)

| Date | Host / state | RSS | PSS | Private / heap+stacks | Binary pages | Notes |
|---|---|---:|---:|---:|---:|---|
| 2026-11-20 | Moonraker idle reference | 56–60.3 MB | 51.5 MB | — | — | Python process |
| 2026-11-22 | `bluev2` pre-memory-pass (9.5 h) | 32.4 MB | — | 24.7 MB | ~7.7 MB | Before memory pass |
| 2026-11-22 | `bluev2` post-memory-pass | 15.4 MB | — | 7.9 MB | 7.6 MB | 16.5 MB startup peak |
| 2026-11-23 | `pink-0` (23.7 h) | 12.5 MB | — | 5.0 MB (`RssAnon`) | 7.5 MB | 6 threads |
| 2026-11-28 | `bluev2` post-listing fix | 14.0 MB | — | — | — | After storing pre-serialized metadata JSON |
| 2026-11-29 | `pink-0` | **11.9 MB** | — | — | — | With `/metrics` enabled |

Pre-memory-pass heap/stack breakdown (`bluev2`, 2026-11-22, 24.7 MB total):
- 749 metadata JSON values cached in memory: `7.9 MB`
- Log buffer: `4.0 MB`
- `redb` cache: `3.7 MB`
- `/proc/net/dev` regex: `0.4 MB`

### Transient memory spikes

- **Thumbnail upload + 5× `metascan` (2026-11-22, synthetic worst-case):** `+~9 MB` for `<1 s` (`31.5 -> 40.1 -> 31.9 MB`), no leak.
- **Argon2id password hashing ([2026-11-21-logins.md](2026-11-21-logins.md)):** `+19 MiB` transient per hash (OWASP parameters: 19 MiB, 2 passes, 1 lane).

---

## 3. Latency & throughput

### `server.files.get_directory` (`bluev2`, 750–752 files, ~897 KB extended JSON)

| Stage / date | Extended listing | Plain listing | With `file_info` | Startup metadata check | Desktop `just bench-listing` |
|---|---:|---:|---:|---:|---:|
| Initial (2026-11-28) | 0.49–0.57 s (532 ms CPU) | 0.13–0.18 s | 0.9 s | 175–223 ms | — |
| Fix 1: resolve folder once, no extra metadata copy | 0.33 s | 0.06 s | — | — | 26 ms |
| Fix 2: move `result` instead of cloning in `json!` | 0.25 s | — | — | — | — |
| Fix 3: store & emit pre-serialized JSON (`Answer::Json`) | **0.07 s** | **0.05 s** | — | **148 ms** | **4.7 ms** |

### `server.history.job` concurrency (`bluev2`, 500 jobs, 50 concurrent over WebSocket)

- **Before (global `request_lock` on reads + full metadata read):** `30.5 ms` avg/request (`84–99 ms` per 50-request chunk).
- **After (lock-free single-row `redb` read + `file_info` reading only thumbnails/error):** **`2.8 ms` avg/request** (`33–70 ms` per 50-request chunk, `~1.5 ms` CPU/request).

### Uploads & metadata extraction

- **Upload + metadata extraction:** `0.4–0.9 s` per upload (2026-11-22).

### Datastore spike (`redb 4.4` vs `SQLite 3`, 2026-11-01)

Measured on Intel i5-12400F, ext4 on NVMe, 2,000 history jobs ([2026-11-01-datastore-spike.md](2026-11-01-datastore-spike.md)):

| Workload | `redb 4.4` | `SQLite 3` (rollback journal, `FULL`) |
|---|---:|---:|
| Setting write, committed | 432 µs | 1,812 µs |
| Setting read | 2 µs | 5 µs |
| History save, committed | 479 µs | 1,920 µs |
| History list, newest 50 | 209 µs | 179 µs |
| History list, between two times | 193 µs | 228 µs |
| Reopen and first list | 0.7 ms | 0.5 ms |
| File size | 1.4 MiB | 1.3 MiB |

At **20,000 jobs**, `redb` history lists stay at `0.2–0.3 ms` while `SQLite` grows to `2.6–2.9 ms` (unindexed count scan).

Live SD-card `redb` commit & metadata read latencies (Prometheus 24h p95 on 2026-12-06):
- **`redb` commit p95 (`orrery_database_commit_duration_seconds_bucket`):** `24.3 ms` on `pink-0`, `20.1 ms` on `bluev2`.
- **Metadata read p95 (`orrery_metadata_read_duration_seconds_bucket`):** `487.5 ms` on `bluev2`.

---

## 4. Binary sizes

All release binaries use `[profile.release]` (`strip = true`, `lto = "thin"`).

### Current release sizes

| Binary | `aarch64-unknown-linux-musl` (Dec 1–6, 2026) | `armv7-unknown-linux-musleabihf` (Nov 22, 2026) |
|---|---:|---:|
| `orrery` | 11,337,768 B (10.81 MiB) | 9,516,464 B (9.08 MiB) |
| `orrery-updater` | 7,580,664 B (7.23 MiB) | 6,293,288 B (6.00 MiB) |
| `orrery-spoolman` | 6,270,512 B (5.98 MiB) | 5,570,312 B (5.31 MiB) |
| `orrery-lighting` | 5,739,208 B (5.47 MiB) | — |
| `orrery-gpio` | 2,805,104 B (2.68 MiB) | — |
| `orrery-import` | 2,555,776 B (2.44 MiB) | 2,339,600 B (2.23 MiB) |

### `orrery` `aarch64` size progression

`4.25 MB` → `6.5 MB` → `8.78 MB` → `9.4 MB` → `9.6 MB` → `9.9 MB` → `10.7 MB` → `11.3 MB` (`11,337,768 B`, Dec 5, 2026).

### Dependency size trade-offs

- **Datastore (`aarch64` spike):** `redb` `+0.98 MB` vs `SQLite` `+1.73 MB` (and avoids `zig` / C cross-compiler).
- **D-Bus:** custom `orrery-dbus` `<0.1 MB` est. vs `zbus` `+1.27–1.56 MB`.
- **Config / TOML:** `toml_edit` `+160 KB`.
- **Auth / logins:** login crates + code `+234 KB` (`112 KB` crates).

---

## 5. Existing instrumentation

- **`GET /metrics` (`crates/orrery/src/metrics.rs`):** Prometheus text format, enabled by default (`[metrics] enabled = true`). Exposes `orrery_build_info` (`version`, `release`, `target`), per-process CPU, RSS, `RssAnon`, threads, context switches (`orrery`, agents, `klippy`), per-endpoint request counts and duration histograms, connection counts, notification counts/messages/bytes (frontends vs agents), metadata read duration histogram, `redb` commit duration histogram, and printer state.
- **Grafana dashboards (`docs/configuration/grafana/`):** Two Grafana 12 dashboards documented in [operations.md](../operations.md#grafana-dashboards) — [`orrery-overview.json`](../configuration/grafana/orrery-overview.json) (**Orrery / Overview**: multi-printer CPU, wakeups, memory by process, requests, notifications, metadata/database timings) and [`orrery-printer.json`](../configuration/grafana/orrery-printer.json) (**Orrery / Printer**: printer state, job progress, temperatures, heaters/fans, Orrery resource usage).
- **`scripts/idle-cost.sh` (`just idle-cost <host> [seconds]`):** Reads `/proc/<pid>/task/*/schedstat` and `/proc/<pid>/status` twice over SSH to report `CPU ms/min`, `wakeups/min`, and `RSS MB` for `orrery` and `orrery-*` processes.
- **`just bench-listing` / `scripts/bench-listing-on.sh` (`just bench-listing-on <host>`):** Times extended directory listings over 750 synthetic files shaped like `bluev2` (`888 KB` metadata), compiled with musl.
- **`[profile.profiling]` (`Cargo.toml`):** Inherits `release`, keeps symbols (`strip = false`, `debug = "line-tables-only"`) for `perf record --call-graph dwarf` on printers via `scripts/printer-test.sh`.

---

## 6. Collecting more data: live systems & Moonraker

### Live Orrery systems (Prometheus & release builds)

1. **7+ day memory & CPU trends:** Query Prometheus over a week of idling and active prints to confirm no memory growth or thread/FD leaks, correlated against `orrery_build_info` (`version`, `release`, `target`):
   ```promql
   # Running version and release vs dev build per printer
   orrery_build_info

   # Resident and private memory (MB) by process
   orrery_process_resident_memory_bytes / 1048576
   orrery_process_private_memory_bytes / 1048576

   # Idle/active CPU core % over 5m windows
   rate(orrery_process_cpu_seconds_total[5m]) * 100
   ```
2. **SD-card `redb` commit & metadata read latency (p95 / p99):** Check real printer storage performance against the NVMe spike:
   ```promql
   histogram_quantile(0.95, sum by (le, instance) (rate(orrery_database_commit_duration_seconds_bucket[1h])))
   histogram_quantile(0.99, sum by (le, instance) (rate(orrery_database_commit_duration_seconds_bucket[1h])))
   histogram_quantile(0.95, sum by (le, instance) (rate(orrery_metadata_read_duration_seconds_bucket[1h])))
   ```
3. **Request latency & notification fanout:**
   ```promql
   histogram_quantile(0.95, sum by (le, instance, endpoint) (rate(orrery_request_duration_seconds_bucket[1h])))
   sum by (instance, kind, name) (rate(orrery_notification_bytes_total[5m]))
   ```
4. **`orrery-lighting` footprint:** Verify `process="<agent>"` (e.g., `lighting` for `[agent lighting]`) in `orrery_process_cpu_seconds_total` and `orrery_process_resident_memory_bytes` both idle and during active live updates (up to 2 Hz).
5. **Track binary sizes in `scripts/dist.sh`:** Have `scripts/dist.sh` print (or write to `dist/sizes-<arch>.txt`) exact byte sizes for each packaged binary on every release build so size jumps are caught in CI.

### Moonraker on the same hardware

1. **Extend `scripts/idle-cost.sh` for arbitrary processes/units:** Currently `idle-cost.sh` hardcodes `pgrep -x 'orrery|orrery-[a-z]+'`. Adding an optional `--unit <name>` / `--pattern <regex>` mode (using `systemctl show -p MainPID --value` or `pgrep -f`) and printing `RssAnon` alongside `VmRSS` lets the exact same script measure Moonraker (`moonraker.service`) and `orrery` side-by-side.
2. **A/B workload client paired with `scripts/printer-test.sh`:** Write a small script (e.g. `scripts/bench-ab.py` or a subcommand) that replays a repeatable Fluidd-like session against `localhost:7125` — WebSocket connect, `printer.objects.subscribe`, `server.files.get_directory` (extended), `server.history.job` bursts (50 concurrent), and a G-code upload — while sampling `/proc/<pid>/stat` and `/proc/<pid>/status` before and after. Run it against Moonraker, switch to `orrery-test` via `scripts/printer-test.sh start`, and run it again on the same printer.
3. **Multi-day Moonraker comparison:** Since Moonraker does not expose `/metrics`, run a lightweight sampler on a test printer during a Moonraker week (via `machine.proc_stats` or a 60 s systemd timer reading `/proc/<pid>/status` and `/proc/<pid>/stat` into a Prometheus `node_exporter` textfile or CSV) so 24 h–7 d RSS/PSS/CPU curves can be overlaid directly against Orrery's `/metrics`.

---

## 7. Unmeasured areas & next priorities

- **`orrery-lighting` (active live updates, up to 2 Hz):** Idle baseline on `bluev2` is now recorded (`4.07 MB` RSS, `0.33 MB` private, `0.133%` CPU, `245.8` ctx sw/min); active live updates (at most 2 Hz for `thermometer`/`progress`/`bar_graph`/`homing_axes`/Klipper LEDs) are not yet measured.
- **`spawn_blocking` commits (2026-11-30):** Impact on Tokio worker wakeups is unmeasured.
- **`LazyLock` regex caching:** Impact on CPU/allocations vs the earlier `0.4 MB` `/proc/net/dev` regex cost is unmeasured.
- **7+ day memory stability:** Needs Prometheus retention over multiple days and prints to confirm no slow growth.
