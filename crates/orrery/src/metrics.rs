//! `GET /metrics`: Orrery's and Klipper's numbers in Prometheus's text format
//! (docs/design/2026-11-28-performance-and-metrics.md).
//!
//! Counting costs a lock or an atomic add per request and notification. Everything else, such
//! as process numbers from `/proc` and the printer's values from orrery's own Klipper
//! subscription, is read only when a scrape comes. `[metrics] enabled = false` turns off the
//! endpoint and the counting; `printer = false` leaves the printer out.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use serde_json::{Map, Value};
use tokio::sync::broadcast;

use crate::config::Config;
use crate::server::{App, Event};

/// Upper bounds, in seconds, of a duration histogram's buckets.
const BUCKETS: [f64; 14] = [0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0];

/// Print states that `print_stats` reports.
const PRINT_STATES: &[&str] = &["standby", "printing", "paused", "complete", "cancelled", "error"];
const KLIPPY_STATES: &[&str] = &["disconnected", "startup", "ready", "error", "shutdown"];

/// A duration histogram that can be shared without a lock.
pub struct Histogram {
    buckets: [AtomicU64; BUCKETS.len()],
    count: AtomicU64,
    sum_ns: AtomicU64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self::new()
    }
}

impl Histogram {
    pub const fn new() -> Self {
        Self {
            buckets: [const { AtomicU64::new(0) }; BUCKETS.len()],
            count: AtomicU64::new(0),
            sum_ns: AtomicU64::new(0),
        }
    }

    pub fn observe(&self, d: Duration) {
        let secs = d.as_secs_f64();
        // Increment `count` before the bucket with SeqCst so `write` (which reads buckets then
        // `count` with SeqCst) never observes a bucket total larger than `+Inf` (`count`).
        self.count.fetch_add(1, Ordering::SeqCst);
        if let Some(i) = BUCKETS.iter().position(|&b| secs <= b) {
            self.buckets[i].fetch_add(1, Ordering::SeqCst);
        }
        self.sum_ns.fetch_add(u64::try_from(d.as_nanos()).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    /// Writes the `_bucket`, `_sum`, and `_count` lines; `labels` is empty or ends with a comma.
    fn write(&self, out: &mut String, name: &str, labels: &str) {
        let mut total = 0;
        for (b, n) in BUCKETS.iter().zip(&self.buckets) {
            total += n.load(Ordering::SeqCst);
            let _ = writeln!(out, "{name}_bucket{{{labels}le=\"{b}\"}} {total}");
        }
        let count = self.count.load(Ordering::SeqCst);
        let _ = writeln!(out, "{name}_bucket{{{labels}le=\"+Inf\"}} {count}");
        let labels = labels.trim_end_matches(',');
        let labels = if labels.is_empty() { String::new() } else { format!("{{{labels}}}") };
        let sum = self.sum_ns.load(Ordering::Relaxed) as f64 / 1e9;
        let _ = writeln!(out, "{name}_sum{labels} {sum}");
        let _ = writeln!(out, "{name}_count{labels} {count}");
    }
}

#[derive(Default)]
struct RequestStats {
    duration: Histogram,
    codes: BTreeMap<u16, u64>,
}

#[derive(Default, Clone, Copy)]
struct Sent {
    messages: u64,
    bytes: u64,
}

#[derive(Default)]
struct NotifyStats {
    count: u64,
    frontends: Sent,
    agents: Sent,
}

/// The label a response carries for the endpoint that answered it, so the HTTP layer can count
/// the request under the endpoint's registered path.
#[derive(Clone)]
pub struct EndpointLabel(pub String);

pub struct Metrics {
    pub enabled: bool,
    pub printer: bool,
    /// (endpoint, method, transport)
    requests: Mutex<BTreeMap<(String, &'static str, &'static str), RequestStats>>,
    notifications: Mutex<BTreeMap<String, NotifyStats>>,
    /// The time of each metadata read.
    pub metadata_reads: Histogram,
    /// Each process's threads, so a thread that exits doesn't take its switches out of the count.
    switches: Mutex<HashMap<u32, Switches>>,
}

impl Metrics {
    pub fn new(config: &Config) -> Result<Self> {
        // Read without recording, so `server.config` stays Moonraker's.
        let table = config.section_json("metrics").unwrap_or_default();
        let flag = |key: &str| match table.get(key) {
            None => Ok(true),
            Some(Value::Bool(b)) => Ok(*b),
            Some(other) => Err(anyhow::anyhow!("[metrics] {key}: {other} isn't true or false")),
        };
        let enabled = flag("enabled")?;
        let printer = flag("printer")?;
        Ok(Self {
            enabled,
            printer,
            requests: Mutex::default(),
            notifications: Mutex::default(),
            metadata_reads: Histogram::new(),
            switches: Mutex::default(),
        })
    }

    pub fn record_request(
        &self,
        endpoint: &str,
        method: &'static str,
        transport: &'static str,
        code: u16,
        d: Duration,
    ) {
        if !self.enabled {
            return;
        }
        let mut requests = self.requests.lock().expect("metrics lock");
        let key = (endpoint.to_owned(), method, transport);
        let stats = requests.entry(key).or_default();
        stats.duration.observe(d);
        *stats.codes.entry(code).or_default() += 1;
    }

    /// One notification, sent as `bytes` to `frontends` and `agents` connections.
    pub fn record_notification(&self, name: &str, bytes: usize, frontends: usize, agents: usize) {
        if !self.enabled {
            return;
        }
        let mut all = self.notifications.lock().expect("metrics lock");
        let stats = match all.get_mut(name) {
            Some(s) => s,
            None => all.entry(name.to_owned()).or_default(),
        };
        stats.count += 1;
        for (sent, n) in [(&mut stats.frontends, frontends), (&mut stats.agents, agents)] {
            sent.messages += n as u64;
            sent.bytes += (n * bytes) as u64;
        }
    }
}

pub fn start(app: &Arc<App>) {
    if app.metrics.enabled && app.metrics.printer {
        tokio::spawn(follow_events(app.clone(), app.events.subscribe()));
    }
}

/// Adds the print's progress and the part fan to orrery's subscription, which has the sensors
/// and `print_stats` already.
async fn follow_events(app: Arc<App>, mut rx: broadcast::Receiver<Event>) {
    loop {
        match rx.recv().await {
            Ok(Event::KlippyReady) => {
                let mut sub = Map::new();
                sub.insert("virtual_sdcard".into(), Value::from(vec!["progress"]));
                sub.insert("fan".into(), Value::from(vec!["speed"]));
                if let Err(e) = app.klippy.subscribe_host(&app, sub).await {
                    tracing::debug!("Can't subscribe to the print's progress for metrics: {e}");
                }
            }
            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Renders `orrery_build_info` with the running binary's version, release flag, and target.
fn render_build_info(out: &mut String) {
    header(out, "orrery_build_info", "gauge", "Version and build metadata for the running orrery binary.");
    let _ = writeln!(
        out,
        "orrery_build_info{{version=\"{}\",release=\"{}\",target=\"{}\"}} 1",
        escape(orrery_build::VERSION),
        orrery_build::RELEASE,
        escape(orrery_build::TARGET),
    );
}

/// The text Prometheus reads.
pub fn render(app: &App) -> String {
    let m = &app.metrics;
    let mut out = String::with_capacity(16 * 1024);
    render_build_info(&mut out);

    let mut processes = vec![("orrery".to_owned(), std::process::id())];
    processes.extend(app.agents.started_processes());
    if let Some(pid) = app.klippy.pid() {
        processes.push(("klippy".to_owned(), pid));
    }
    let stats: Vec<(String, ProcessStats, u32)> =
        processes.into_iter().filter_map(|(name, pid)| Some((name, ProcessStats::read(pid)?, pid))).collect();
    let stats: Vec<(String, ProcessStats)> = {
        let mut switches = m.switches.lock().expect("metrics lock");
        switches.retain(|pid, _| stats.iter().any(|(_, _, p)| p == pid));
        stats
            .into_iter()
            .map(|(name, mut s, pid)| {
                (s.voluntary, s.involuntary) = switches.entry(pid).or_default().update(task_switches(pid));
                (name, s)
            })
            .collect()
    };
    let per_process = |out: &mut String, name: &str, kind: &str, help: &str, value: &dyn Fn(&ProcessStats) -> f64| {
        header(out, name, kind, help);
        for (process, s) in &stats {
            let _ = writeln!(out, "{name}{{process=\"{}\"}} {}", escape(process), value(s));
        }
    };
    per_process(&mut out, "orrery_process_cpu_seconds_total", "counter", "CPU time used, user and system.", &|s| {
        s.cpu_seconds
    });
    per_process(&mut out, "orrery_process_resident_memory_bytes", "gauge", "Resident memory.", &|s| s.rss as f64);
    per_process(
        &mut out,
        "orrery_process_private_memory_bytes",
        "gauge",
        "Resident memory that isn't the program's pages or shared files (RssAnon).",
        &|s| s.anon as f64,
    );
    per_process(&mut out, "orrery_process_threads", "gauge", "Threads.", &|s| s.threads as f64);
    header(&mut out, "orrery_process_context_switches_total", "counter", "Times the process gave up or lost the CPU.");
    for (process, s) in &stats {
        let p = escape(process);
        let _ = writeln!(
            out,
            "orrery_process_context_switches_total{{process=\"{p}\",kind=\"voluntary\"}} {}",
            s.voluntary
        );
        let _ = writeln!(
            out,
            "orrery_process_context_switches_total{{process=\"{p}\",kind=\"involuntary\"}} {}",
            s.involuntary
        );
    }

    {
        let requests = m.requests.lock().expect("metrics lock");
        header(&mut out, "orrery_requests_total", "counter", "Requests answered, by endpoint and status.");
        for ((endpoint, method, transport), s) in requests.iter() {
            for (code, n) in &s.codes {
                let _ = writeln!(
                    out,
                    "orrery_requests_total{{endpoint=\"{}\",method=\"{method}\",transport=\"{transport}\",code=\"{code}\"}} {n}",
                    escape(endpoint)
                );
            }
        }
        header(&mut out, "orrery_request_duration_seconds", "histogram", "Time to answer a request.");
        for ((endpoint, method, transport), s) in requests.iter() {
            let labels = format!("endpoint=\"{}\",method=\"{method}\",transport=\"{transport}\",", escape(endpoint));
            s.duration.write(&mut out, "orrery_request_duration_seconds", &labels);
        }
    }

    let (frontends, agents) = app.client_counts();
    header(&mut out, "orrery_connections", "gauge", "Websocket and socket connections.");
    let _ = writeln!(out, "orrery_connections{{kind=\"frontend\"}} {frontends}");
    let _ = writeln!(out, "orrery_connections{{kind=\"agent\"}} {agents}");
    {
        let all = m.notifications.lock().expect("metrics lock");
        header(&mut out, "orrery_notifications_total", "counter", "Notifications sent, by name.");
        for (name, s) in all.iter() {
            let _ = writeln!(out, "orrery_notifications_total{{name=\"{}\"}} {}", escape(name), s.count);
        }
        for (metric, help, value) in [
            ("orrery_notification_messages_total", "Notification messages, one per connection.", 0),
            ("orrery_notification_bytes_total", "Bytes of notification messages.", 1),
        ] {
            header(&mut out, metric, "counter", help);
            for (name, s) in all.iter() {
                for (kind, sent) in [("frontend", s.frontends), ("agent", s.agents)] {
                    let n = if value == 0 { sent.messages } else { sent.bytes };
                    let _ = writeln!(out, "{metric}{{name=\"{}\",kind=\"{kind}\"}} {n}", escape(name));
                }
            }
        }
    }

    header(&mut out, "orrery_metadata_read_duration_seconds", "histogram", "Time to read a file's metadata.");
    m.metadata_reads.write(&mut out, "orrery_metadata_read_duration_seconds", "");
    header(&mut out, "orrery_database_commit_duration_seconds", "histogram", "Time to commit a database write.");
    app.database.commit_time.write(&mut out, "orrery_database_commit_duration_seconds", "");

    let state = app.klippy.state().0.as_str();
    header(&mut out, "orrery_klippy_state", "gauge", "Klipper's state, as orrery sees it: 1 for the current one.");
    for s in KLIPPY_STATES {
        let _ = writeln!(out, "orrery_klippy_state{{state=\"{s}\"}} {}", u8::from(*s == state));
    }

    if m.printer {
        render_printer(app, &mut out);
    }
    out
}

/// The printer's sensors and print, from orrery's own subscription.
fn render_printer(app: &App, out: &mut String) {
    let mut objects: Vec<(String, Value)> =
        app.data_store.sensor_names().into_iter().filter_map(|n| Some((n.clone(), app.klippy.cached(&n)?))).collect();
    if let Some(fan) = app.klippy.cached("fan") {
        objects.push(("fan".to_owned(), fan));
    }
    render_objects(&objects, &app.data_store.heater_names(), out);

    let Some(stats) = app.klippy.cached("print_stats") else { return };
    let state = stats.get("state").and_then(Value::as_str).unwrap_or("");
    header(out, "klipper_print_state", "gauge", "The print's state: 1 for the current one.");
    for s in PRINT_STATES {
        let _ = writeln!(out, "klipper_print_state{{state=\"{s}\"}} {}", u8::from(*s == state));
    }
    let number = |v: Option<&Value>| v.and_then(Value::as_f64);
    let info = stats.get("info");
    let progress = app.klippy.cached("virtual_sdcard").and_then(|v| v.get("progress").and_then(Value::as_f64));
    for (value, name, help) in [
        (number(stats.get("print_duration")), "klipper_print_duration_seconds", "Time spent printing in this job."),
        (number(stats.get("total_duration")), "klipper_print_total_duration_seconds", "Time since this job started."),
        (number(stats.get("filament_used")), "klipper_print_filament_used_mm", "Filament used in this job."),
        (progress, "klipper_print_progress_ratio", "How far the file has been read, 0 to 1."),
        (number(info.and_then(|i| i.get("current_layer"))), "klipper_print_layer", "The layer printing now."),
        (number(info.and_then(|i| i.get("total_layer"))), "klipper_print_layers", "The job's layers."),
    ] {
        if let Some(value) = value {
            header(out, name, "gauge", help);
            let _ = writeln!(out, "{name} {value}");
        }
    }
}

/// Each object's temperature, target, heater power, and fan speed. Only `heaters` get a power:
/// newer Klipper and Kalico report one for fans too.
fn render_objects(objects: &[(String, Value)], heaters: &[String], out: &mut String) {
    for (field, name, help) in [
        ("temperature", "klipper_temperature_celsius", "A sensor's or heater's temperature."),
        ("target", "klipper_target_temperature_celsius", "A heater's or temperature fan's target temperature."),
        ("power", "klipper_heater_power_ratio", "A heater's power, 0 to 1."),
        ("speed", "klipper_fan_speed_ratio", "A fan's speed, 0 to 1."),
    ] {
        let values: Vec<(&str, f64)> = objects
            .iter()
            .filter(|(o, _)| field != "power" || heaters.contains(o))
            .filter_map(|(o, v)| Some((o.as_str(), v.get(field)?.as_f64()?)))
            .collect();
        if values.is_empty() {
            continue;
        }
        header(out, name, "gauge", help);
        for (object, value) in values {
            let _ = writeln!(out, "{name}{{object=\"{}\"}} {value}", escape(object));
        }
    }
}

fn header(out: &mut String, name: &str, kind: &str, help: &str) {
    let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
}

/// A label value with `\`, `"`, and line breaks escaped, as the text format needs.
fn escape(value: &str) -> std::borrow::Cow<'_, str> {
    if !value.contains(['\\', '"', '\n']) {
        return value.into();
    }
    value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").into()
}

#[derive(Debug, Default, PartialEq)]
struct ProcessStats {
    cpu_seconds: f64,
    rss: u64,
    anon: u64,
    threads: u64,
    voluntary: u64,
    involuntary: u64,
}

impl ProcessStats {
    fn read(pid: u32) -> Option<Self> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        Self::parse(&stat, &status, rustix::param::clock_ticks_per_second())
    }

    fn parse(stat: &str, status: &str, ticks: u64) -> Option<Self> {
        // The name in parentheses can hold spaces, so the fields start after the last `)`.
        // `utime` and `stime` are fields 14 and 15; the state, field 3, comes first here.
        let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
        let utime: u64 = fields.get(11)?.parse().ok()?;
        let stime: u64 = fields.get(12)?.parse().ok()?;
        let mut s = Self { cpu_seconds: (utime + stime) as f64 / ticks.max(1) as f64, ..Self::default() };
        for line in status.lines() {
            let Some((key, value)) = line.split_once(':') else { continue };
            let number = || value.split_whitespace().next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
            match key {
                "VmRSS" => s.rss = number() * 1024,
                "RssAnon" => s.anon = number() * 1024,
                "Threads" => s.threads = number(),
                _ => {}
            }
        }
        Some(s)
    }
}

/// A process's context switches: the threads running now, and those that have exited.
#[derive(Default)]
struct Switches {
    /// The last count of each thread, by thread id.
    threads: HashMap<u32, (u64, u64)>,
    /// What exited threads had at the last scrape that saw them.
    retired: (u64, u64),
}

impl Switches {
    /// Takes each thread's (voluntary, involuntary) count now, and gives the process's totals.
    fn update(&mut self, now: HashMap<u32, (u64, u64)>) -> (u64, u64) {
        for (tid, (v, i)) in &self.threads {
            if !now.contains_key(tid) {
                self.retired.0 += v;
                self.retired.1 += i;
            }
        }
        self.threads = now;
        self.threads.values().fold(self.retired, |(v, i), (tv, ti)| (v + tv, i + ti))
    }
}

/// Each thread's voluntary and involuntary context switches. `/proc/<pid>/status` has only
/// the main thread's.
fn task_switches(pid: u32) -> HashMap<u32, (u64, u64)> {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else { return HashMap::new() };
    tasks
        .flatten()
        .filter_map(|t| {
            let tid = t.file_name().to_str()?.parse().ok()?;
            Some((tid, parse_switches(&std::fs::read_to_string(t.path().join("status")).ok()?)))
        })
        .collect()
}

fn parse_switches(status: &str) -> (u64, u64) {
    let mut out = (0, 0);
    for line in status.lines() {
        let Some((key, value)) = line.split_once(':') else { continue };
        let n = || value.trim().parse().unwrap_or(0);
        match key {
            "voluntary_ctxt_switches" => out.0 = n(),
            "nonvoluntary_ctxt_switches" => out.1 = n(),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn histogram_buckets_are_cumulative() {
        let h = Histogram::new();
        h.observe(Duration::from_micros(300));
        h.observe(Duration::from_millis(3));
        h.observe(Duration::from_secs(20));
        let mut out = String::new();
        h.write(&mut out, "x", "a=\"b\",");
        assert!(out.contains("x_bucket{a=\"b\",le=\"0.0005\"} 1\n"), "{out}");
        assert!(out.contains("x_bucket{a=\"b\",le=\"0.005\"} 2\n"), "{out}");
        assert!(out.contains("x_bucket{a=\"b\",le=\"10\"} 2\n"), "{out}");
        assert!(out.contains("x_bucket{a=\"b\",le=\"+Inf\"} 3\n"), "{out}");
        assert!(out.contains("x_count{a=\"b\"} 3\n"), "{out}");
        assert!(out.contains("x_sum{a=\"b\"} 20.0033\n"), "{out}");
    }

    #[test]
    fn histogram_without_labels() {
        let h = Histogram::new();
        let mut out = String::new();
        h.write(&mut out, "x", "");
        assert!(out.contains("x_bucket{le=\"+Inf\"} 0\n") && out.contains("x_count 0\n"), "{out}");
    }

    #[test]
    fn config_options() {
        let parse = |text: &str| {
            let mut config = Config::parse("[server]\n").unwrap();
            config.parse_toml(text, std::path::Path::new("orrery.toml")).unwrap();
            Metrics::new(&config)
        };
        let m = parse("").unwrap();
        assert!(m.enabled && m.printer);
        let m = parse("[metrics]\nenabled = false\nprinter = false\n").unwrap();
        assert!(!m.enabled && !m.printer);
        let e = parse("[metrics]\nenabled = \"no\"\n").err().unwrap();
        assert_eq!(e.to_string(), "[metrics] enabled: \"no\" isn't true or false");
    }

    #[test]
    fn label_escaping() {
        assert_eq!(escape("temperature_sensor chamber"), "temperature_sensor chamber");
        assert_eq!(escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }

    #[test]
    fn process_stats_from_proc() {
        let stat = "1234 (orrery (x) y) S 1 1234 1234 0 -1 4194560 2385 0 0 0 150 50 0 0 20 0 6 0 123 0 0";
        let status = "Name:\torrery\nThreads:\t6\nVmRSS:\t   12980 kB\nRssAnon:\t    5000 kB\n\
                      voluntary_ctxt_switches:\t100\nnonvoluntary_ctxt_switches:\t7\n";
        let s = ProcessStats::parse(stat, status, 100).unwrap();
        assert_eq!(
            s,
            ProcessStats {
                cpu_seconds: 2.0,
                rss: 12980 * 1024,
                anon: 5000 * 1024,
                threads: 6,
                ..ProcessStats::default()
            }
        );
        assert_eq!(parse_switches(status), (100, 7));
    }

    #[test]
    fn switches_keep_counting_exited_threads() {
        let mut sw = Switches::default();
        assert_eq!(sw.update([(1, (10, 1)), (2, (5, 2))].into()), (15, 3));
        // Thread 2 exits and thread 3 starts: the total never goes down.
        assert_eq!(sw.update([(1, (12, 1)), (3, (1, 0))].into()), (18, 3));
        assert_eq!(sw.update([(1, (13, 1))].into()), (19, 3));
    }

    #[test]
    fn switches_count_every_thread() {
        // Threads that sleep often switch many times; /proc/<pid>/status counts only the main one.
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let threads: Vec<_> = (0..3)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(100));
        let pid = std::process::id();
        let all = task_switches(pid);
        let main = parse_switches(&std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap());
        stop.store(true, Ordering::Relaxed);
        for t in threads {
            t.join().unwrap();
        }
        assert!(all.len() >= 4, "{all:?}");
        let total: u64 = all.values().map(|(v, _)| v).sum();
        assert!(total >= main.0 + 3 * 20, "all threads {total}, main thread {}", main.0);
    }

    #[test]
    fn own_process_is_readable() {
        let s = ProcessStats::read(std::process::id()).unwrap();
        assert!(s.rss > 0 && s.threads >= 1);
    }

    #[test]
    fn build_info_includes_version_release_and_target() {
        let mut out = String::new();
        render_build_info(&mut out);
        let expected = format!(
            "orrery_build_info{{version=\"{}\",release=\"{}\",target=\"{}\"}} 1",
            orrery_build::VERSION,
            orrery_build::RELEASE,
            orrery_build::TARGET,
        );
        assert!(out.contains("# TYPE orrery_build_info gauge"), "{out}");
        assert!(out.contains(&expected), "{out}");
    }

    #[test]
    fn requests_and_notifications_are_counted_only_when_enabled() {
        let config = Config::parse("[server]\n").unwrap();
        let mut m = Metrics::new(&config).unwrap();
        m.record_request("/server/info", "get", "http", 200, Duration::from_millis(1));
        m.record_request("/server/info", "get", "http", 200, Duration::from_millis(1));
        m.record_notification("proc_stat_update", 100, 2, 3);
        assert_eq!(m.requests.lock().unwrap().values().next().unwrap().codes[&200], 2);
        let n = &m.notifications.lock().unwrap()["proc_stat_update"];
        assert_eq!((n.count, n.frontends.bytes, n.agents.messages), (1, 200, 3));

        m.enabled = false;
        m.record_request("/server/info", "get", "http", 200, Duration::from_millis(1));
        assert_eq!(m.requests.lock().unwrap().values().next().unwrap().codes[&200], 2);
    }

    #[test]
    fn fans_are_not_heaters() {
        let objects = vec![
            ("extruder".to_owned(), json!({"temperature": 210.5, "target": 210.0, "power": 0.4})),
            ("fan".to_owned(), json!({"power": 0.5, "value": 0.5, "speed": 0.5, "rpm": null})),
            (
                "temperature_fan sbc_fan".to_owned(),
                json!({"power": 0.0, "speed": 0.0, "temperature": 54.09, "target": 55.0}),
            ),
        ];
        let mut out = String::new();
        render_objects(&objects, &["extruder".to_owned()], &mut out);
        let power: Vec<&str> = out.lines().filter(|l| l.starts_with("klipper_heater_power_ratio{")).collect();
        assert_eq!(power, ["klipper_heater_power_ratio{object=\"extruder\"} 0.4"]);
        assert!(out.contains("klipper_fan_speed_ratio{object=\"fan\"} 0.5"));
        assert!(out.contains("klipper_fan_speed_ratio{object=\"temperature_fan sbc_fan\"} 0"));
        assert!(out.contains("klipper_target_temperature_celsius{object=\"temperature_fan sbc_fan\"} 55"));
    }

    #[test]
    fn histogram_buckets_never_exceed_count_under_concurrency() {
        let hist = Arc::new(Histogram::new());
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writers: Vec<_> = (0..2)
            .map(|_| {
                let hist = hist.clone();
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        hist.observe(Duration::from_millis(1));
                    }
                })
            })
            .collect();
        for _ in 0..500 {
            let mut out = String::new();
            hist.write(&mut out, "h", "");
            let mut last_bucket = 0u64;
            let mut count = 0u64;
            for line in out.lines() {
                if let Some(v) = line.strip_prefix("h_bucket{").and_then(|l| l.rsplit_once(' ')).map(|(_, n)| n) {
                    let n: u64 = v.parse().unwrap();
                    assert!(n >= last_bucket, "non-monotonic bucket in:\n{out}");
                    last_bucket = n;
                } else if let Some(n) = line.strip_prefix("h_count ") {
                    count = n.parse().unwrap();
                }
            }
            assert_eq!(last_bucket, count, "bucket +Inf mismatch in:\n{out}");
        }
        stop.store(true, Ordering::Relaxed);
        for w in writers {
            w.join().unwrap();
        }
    }
}
