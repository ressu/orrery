# Performance and metrics

**Status (2026-11-28):** decided with the user (see [Decisions](#decisions)). The metrics
endpoint is being built.

The notes record several costs that are worth fixing, but most numbers are one-off
measurements. This note collects them, says what to measure for each, and proposes a Prometheus
endpoint so the printers report the same numbers all the time, before and after each fix.

## Known costs

| # | Cost | Measured | Where it was noted |
|---|---|---|---|
| 1 | Each idle agent uses about 150 s of CPU a day | 2026-11-28, both printers: 97 to 131 ms of CPU and 79 to 170 wakeups a minute for `orrery-spoolman`, `orrery-updater`, and `orrery-gpio` | `2026-11-23-buttons-and-actions.md` |
| 2 | An idle Orrery uses about 1.2% of a core | 2026-11-28: 704 ms (pink-0) and 770 ms (bluev2) of CPU a minute, 27 to 38 wakeups a second. Moonraker idles at about 1% | `2026-11-15-plugin-interface.md`, `2026-11-23-buttons-and-actions.md` |
| 3 | `server.files.get_directory` costs about 0.6 ms of CPU per file | bluev2, 752 files: extended 0.57 s (532 ms CPU), plain 0.14 to 0.18 s, with `file_info` 0.9 s | memory `fluidd-jobs-list-lag` |
| 4 | An upload with metadata takes 0.4 to 0.9 s and about 9 MB for under a second | 2026-11-22, synthetic worst-case thumbnails | `2026-11-15-plugin-interface.md` |
| 5 | Memory over a long run or a print is unknown | Orrery 15.4 MB and `orrery-spoolman` 4.9 MB after a restart; the agent was once 8.9 MB. 2026-11-28: Orrery 13 to 17 MB after 10 hours | `2026-11-01-orrery-plan.md`, "Open work" 1 |
| 6 | redb on an SD card is unmeasured | The spike measured NVMe only | `2026-11-01-datastore-spike.md` |

The 2026-11-28 numbers come from `scripts/idle-cost.sh`, which reads each process's
`/proc/<pid>/task/*/schedstat` twice, a minute apart.

### What each needs

1. **Agents' wakeups.** `App::notify` (`crates/orrery/src/server.rs`) sends every
   notification to every client, agents too, so the once-a-second `notify_proc_stat_update`
   wakes each agent, which parses and drops it. That is about 2 ms of CPU each time. The likely
   fix: agents get only the notifications they ask for. Agents are Orrery's own, so this changes
   nothing for Moonraker's clients. Check: `idle-cost.sh` before and after; the goal is an idle
   agent that doesn't wake.
2. **Orrery's idle CPU.** The suspects are the once-a-second `proc_stats` sample (it reads
   several `/proc` and `/sys` files), Klipper's status updates, and the multi-threaded tokio
   runtime's wakeups. Check: `perf record` on bluev2 with the `profiling` build (below), idle,
   for a few minutes. No goal yet: first see where it goes.
3. **Listing.** Profile one extended listing of bluev2's 752 files with `perf`, then make a
   benchmark that builds a database with as many files, so changes can be tried without the
   printer. This comes before paging (memory `file-list-paging-backlog`), which needs
   sorting by metadata and history and would make the same work slower.
4. **Uploads.** Metrics give the time of each metadata read; nothing to do unless they show a
   problem.
5. **Memory.** Metrics record it all the time, so a print and a week of idling answer it.
6. **redb.** Metrics record each commit's time on the printers' real cards.

### Profiling builds

The release build is stripped (`[profile.release] strip = true`), so `perf` shows no function
names. A `profiling` profile inherits `release`, keeps symbols, and adds line tables:

```sh
cargo build --profile profiling --target aarch64-unknown-linux-musl -p orrery
```

It runs on a printer as a development build, through `orrery-test`.

## Metrics

Orrery answers `GET /metrics` with the Prometheus text format. Prometheus pulls it, so a
printer that nobody scrapes pays only for counting.

### What it reports

- **Processes:** for Orrery and each agent it started, CPU seconds, resident and private memory,
  threads, and voluntary and involuntary context switches, read from `/proc` when the scrape
  comes. The label `process` is `orrery`, `klippy`, or the agent's name, such as
  `spoolman`.
- **Requests:** a count for each endpoint, transport, and status, and a duration histogram for
  each endpoint and transport. The endpoint label is the registered path, such as
  `/server/files/directory`, which `server.files.get_directory` calls too; a path that isn't registered is `other`, so a client can't make
  new labels.
- **Connections:** clients connected, frontends and agents apart; notifications sent, by name,
  with the messages and bytes they took, frontends and agents apart.
- **Klipper:** its state, and its process's CPU and memory, as for an agent. Orrery finds its
  process id from the socket's peer.
- **Files and the database:** the time of each metadata read, and of each redb commit.
- **The printer,** unless `printer = false`: each sensor's temperature, target, and power or
  speed; the print's state, durations, filament used, and progress. They come from Orrery's own
  subscription to Klipper, read when the scrape comes.

The host's CPU, memory, temperatures, disks, and network are out of scope: Orrery isn't general
monitoring software (user, 2026-11-28), and `node_exporter` does that.

### What it costs

Counting is one or two atomic adds per request or notification. A histogram is a dozen
counters, made the first time its endpoint is called, so about a hundred endpoints cost tens of
KB. The text format is simple, so Orrery writes it itself, without a crate. A scrape reads
`/proc` for each process and writes a few hundred lines; `/metrics` reports its own time like
any other request, so the cost is measured, not guessed. Each change checks the binary size and
idle numbers with `idle-cost.sh`.

### Access

`/metrics` needs `viewer`, as `machine.proc_stats` does. Prometheus can send a key in
`X-Api-Key` with `http_headers` in its scrape config (Prometheus 2.55 and later), so Orrery
needs no new way to authenticate:

```yaml
scrape_configs:
  - job_name: orrery
    scheme: https
    static_configs:
      - targets: [bluev2.home.ressukka.net, pink-0.home.ressukka.net]
    http_headers:
      X-Api-Key:
        files: [/etc/prometheus/orrery.key]
```

A Prometheus host on a network that has `viewer` needs no key. `Authorization: Bearer <key>`
is the more standard way, and may come later, with its own look in the authorization note.

The path is `/metrics`, Prometheus's usual one, not under `/server/` (user, 2026-11-28). A
reverse proxy that forwards only some paths must forward it too; the docs don't name proxy
software.

### Config

```toml
[metrics]
enabled = true   # false: no /metrics, and requests aren't counted
printer = true   # false: only Orrery's own numbers
```

## Order

1. A `profiling` build profile and `scripts/idle-cost.sh`. (Done with this note.)
2. The metrics endpoint (built: `crates/orrery/src/metrics.rs`, `docs/configuration/metrics.md`),
   released, and scraped from both printers, so the fixes below have a
   baseline.
3. Agents' wakeups (1): the clearest cost, with a likely fix. **Done (2026-11-28):** agents ask
   for the notifications they use (`orrery.agent.set_notifications`). On pink-0, idle, over
   two minutes: `orrery-spoolman` 8.1 ms of CPU a minute (was 130), `orrery-updater` 7.1 (was
   113), `orrery-gpio` 0 (was 98), with 50, 4, and 0 wakeups a minute. Orrery's own CPU didn't
   change.
4. Orrery's idle CPU (2): profile, then decide. **Profiled (2026-11-28),** bluev2, idle, 4
   frontends through the local proxy, 676 ms of CPU a minute, `perf record --call-graph dwarf`
   for two minutes on the `profiling` build:

   | Share | What | Avoidable |
   |---|---|---|
   | 25% | `sendto` to frontends. Over loopback TCP the kernel runs the receiving side in the sender's call | No: the messages Moonraker sends |
   | 15% | Klipper's status updates: merging, cloning, and serializing for each subscriber | Partly: less cloning |
   | 12% | `ip -json -det address` every 10 s: the program, and the fork, exec, and exit | Yes: done, below |
   | 6% | The once-a-second `proc_stats` sample | No: Moonraker's `notify_proc_stat_update` |
   | 4% | Each Klipper status event wakes about 6 tasks that ignore it | Yes |
   | 6% | Tokio's scheduler: futex and epoll | A little |
   | 10% | musl's malloc and free, inside the rows above | Only with another allocator, which costs memory |

   **Network interfaces on demand (done):** `machine.system_info` and the webcam address check
   read them again when they're older than 10 seconds, so no answer is staler than Moonraker's,
   and an idle Orrery runs no `ip`. Moonraker reads them every 10 seconds for zeroconf, which
   Orrery doesn't have yet (`no-zeroconf` in `docs/regressions.md`); zeroconf will need to
   know when the addresses change, without polling. A clean before and after needs a quiet printer; the metrics show it over
   a day.

   **Klipper's status updates (done):** subscribers that asked for the same objects share one
   update, picked and written once; the update is moved into the cache instead of copied; and
   Orrery's own subscription sends an event only when `print_stats` changed (`PrintStats`), so
   temperatures no longer wake the six tasks that follow events.

   **Both, measured** on bluev2 over three quiet minutes, with 4 frontends and the same 12
   messages a second to them: 538 ms of CPU a minute, 0.90% of a core (was 676, 1.13%), and
   1294 wakeups a minute (was 1728). That's below Moonraker's idle 1%. Afterwards malloc, free,
   and realloc take 12.7% of Orrery's CPU, and `mmap` and `munmap` 4.5%.

   **Found while measuring:** a client asked for 1022 history jobs one by one, with
   `server.history.job`, in about five minutes. They took 27 ms each on average, waiting
   included. Worth a look with the listing (3).

   **Job history (done):** the client was Fluidd, which asks for the job of each file it
   lists that has a `job_id`, 50 requests at a time, each with its `file_info`. One request
   took Orrery about 2 ms, but every read of a job took the history lock, Moonraker's
   `request_lock`, so the 50 waited for each other: 30.5 ms each on bluev2, by the metrics.
   Reads no longer take it: a job is one row, read in one redb transaction, so it's never
   half written. Writes still take turns. And `file_info` now reads only the thumbnails and
   the read error from a file's stored metadata, not the whole record, which was half of
   each request's work.

   Measured on bluev2 with 500 jobs, 50 at a time over one websocket, as Fluidd sends them:
   a chunk takes 33 to 70 ms (was 84 to 99 ms), and Orrery's metrics give 2.8 ms a request
   (was 30.5 ms). The answers were byte for byte the same. What's left is about 1.5 ms of
   CPU a request, mostly parsing each job's row and writing it out again; the test client,
   in Python on the printer, used as much CPU as Orrery did. Fluidd asking once for all the
   jobs it needs, instead of once each, would save more than making each request cheaper.
5. Listing (3): profile, benchmark, fix; then paging.

   **Profiled** on bluev2 (750 files, 897 KB extended): 0.49 to 0.53 s for an extended listing,
   0.13 s for a plain one. In the profile, resolving each file's path (`realpath`, a system
   call for each part of the path) took 7%, and copying the answer (`json!` copies the file
   lists) about 12%, with the frees after both. Most of the rest went to parsing each file's
   stored metadata into JSON values, copying them, serializing them again, and freeing them.

   **First fix (done):** the folder is resolved once and only symlinks one by one, each file's
   metadata is read once, and nothing is copied. Extended listings take 0.33 s, plain ones
   0.06 s.

   **The benchmark (done):** `just bench-listing` builds a folder of 750 empty files with
   stored metadata shaped like bluev2's (888 KB, against bluev2's 897 KB), and times the
   listing and the answer's text apart, for musl as the release builds are. `just
   bench-listing-on <host>` runs the same on a printer: on bluev2 it gave 330 ms, as the
   real listing did. A musl build on a desktop is about ten times faster, in the same
   proportions.

   **Second fix (done):** answers were copied whole before being written out, because
   `json!({"result": result})` copies `result`. Moving the result in instead halved the
   answer's half on bluev2: 151 ms to 73 ms. The listing now takes 0.25 s there.

   **Third fix (done):** 179 ms of the 251 was the listing itself, mostly parsing each
   file's stored metadata into JSON values only to write them out again. Each file's
   metadata is now kept as the JSON text clients see, with the size, the modified time, and
   Orrery's own `_` keys apart, and a listing copies that text into its answer. Handlers
   can answer with JSON text (`Answer::Json`, `Registry::register_json`) over HTTP and the
   websocket; the folder listing is the only one that does. The store still holds whole
   records, as before, so nothing is converted.

   Measured on bluev2: an extended listing takes 0.07 s (was 0.25 s, and 0.5 s this
   morning), a plain one 0.05 s. Its answers were byte for byte the same as the build
   before, for listings with metadata, with `file_info` too, and plain, disk usage left out.
   Memory (14.0 MB) and the startup metadata check (148 ms, against 175 to 223 ms in earlier
   restarts) didn't change. The benchmark gives 4.7 ms on a desktop, against 26 ms before.

   Why JSON stays (2026-11-28): every listing ends as JSON, so the cheapest stored form is
   the text that's sent. A binary format, with a schema (bincode, rkyv) or without
   (MessagePack, CBOR), is smaller and faster to read field by field, but a listing would
   still convert each file to JSON. Fields Orrery reads itself can sit beside the text, as
   the size and modified time do; paging's sort keys can go there too.
6. Uploads, memory, and redb (4 to 6) from the metrics, once they have a week of data.

## Decisions

User, 2026-11-28:

- **`/metrics` is on by default,** with `[metrics] enabled = false` to turn it off.
- **Design for Prometheus 2.55 or later:** the key goes in `X-Api-Key` with `http_headers`.
  Bearer keys are postponed.
- **No host numbers.** The printers don't run `node_exporter` yet, but Orrery's metrics are
  about Orrery and Klipper only.
- **The printer's basic data is reported,** with an option to leave it out.
- **musl's allocator stays** (user, 2026-11-28). After the fixes it takes about 17% of an idle
  Orrery's CPU, malloc, free, and `mmap` included. mimalloc or jemalloc would be faster but use
  more memory and need C; revisit only if the allocator becomes a real problem. Allocating less
  is the way to save that time.
- **The goal for idle CPU is Moonraker's or lower,** without clever tricks such as sleeping
  longer: just no cycles spent on work nobody needs.
