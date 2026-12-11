//! A server under test: its data folder, a port, and the running process.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};
use tokio::process::{Child, Command};

/// A `printer_data`-style directory: `config/`, `logs/`, `gcodes/`, `database/`, `comms/`, and
/// `tmp/`. Removed on drop, unless kept with `dir.keep()`.
pub struct DataDir {
    pub dir: tempfile::TempDir,
}

impl DataDir {
    /// Makes the folder in `parent`. `label` goes in `case.txt`, to tell kept folders apart.
    pub fn create_in(parent: &Path, label: &str) -> Result<Self> {
        std::fs::create_dir_all(parent)?;
        // The name stays short so the Klippy socket path fits in a unix socket address; the
        // label goes in a file instead.
        let dir = tempfile::Builder::new().prefix("r-").tempdir_in(parent)?;
        for sub in ["config", "logs", "gcodes", "database", "comms", "tmp"] {
            std::fs::create_dir(dir.path().join(sub))?;
        }
        std::fs::write(dir.path().join("case.txt"), format!("{label}\n"))?;
        Ok(Self { dir })
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Klippy's socket. Kept short: unix socket paths are limited to 107 bytes.
    pub fn klippy_socket(&self) -> PathBuf {
        self.path().join("comms/klippy.sock")
    }

    /// Writes files into the data directory: `{path: content}`, with paths inside it.
    pub fn write_files(&self, files: &Map<String, Value>) -> Result<()> {
        for (rel, content) in files {
            let rel = Path::new(rel);
            if rel.is_absolute() || rel.components().any(|c| c == std::path::Component::ParentDir) {
                bail!("files: {} must be a path inside the data directory", rel.display());
            }
            let Some(text) = content.as_str() else {
                bail!("files: the content of {} must be a string", rel.display());
            };
            let path = self.path().join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        }
        Ok(())
    }
}

/// `extra` appended to the `moonraker.conf` text `base`. A section in `extra` replaces the
/// section of the same name in `base`.
pub fn merge_conf(base: &str, extra: &str) -> String {
    let mut conf = base.to_owned();
    for name in section_names(extra) {
        conf = remove_section(&conf, &name);
    }
    conf.push('\n');
    conf.push_str(extra);
    conf
}

fn section_names(conf: &str) -> Vec<String> {
    conf.lines()
        .filter_map(|l| l.trim().strip_prefix('[').and_then(|l| l.strip_suffix(']')))
        .map(str::to_owned)
        .collect()
}

/// Removes `[name]` and its lines, up to the next section header.
fn remove_section(conf: &str, name: &str) -> String {
    let header = format!("[{name}]");
    let mut out = String::new();
    let mut skipping = false;
    for line in conf.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            skipping = trimmed == header;
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// A running server process, on `127.0.0.1` and [`port`](Self::port). Killed on drop.
pub struct ServerProcess {
    child: Child,
    pub port: u16,
    /// What the server is called in errors, such as `orrery`.
    pub name: String,
}

impl ServerProcess {
    /// Starts `cmd` and waits until the server answers `/server/info` on `port`. The command
    /// writes its output where the caller set it up to.
    pub async fn start(mut cmd: Command, name: &str, port: u16) -> Result<Self> {
        cmd.kill_on_drop(true);
        let child = cmd.spawn().with_context(|| format!("starting {name}"))?;
        let mut server = Self { child, port, name: name.to_owned() };
        server.wait_listening(Duration::from_secs(20)).await?;
        Ok(server)
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn ws_url(&self) -> String {
        format!("ws://127.0.0.1:{}/websocket", self.port)
    }

    /// Stops the server process and waits for it to exit.
    pub async fn stop(mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }

    async fn wait_listening(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let client = crate::http_client();
        loop {
            if let Some(status) = self.child.try_wait()? {
                bail!("{} exited during startup ({status})", self.name);
            }
            // A 401 means it's up, but doesn't trust the client: tests about authorization.
            if let Ok(resp) = client.get(format!("{}/server/info", self.base_url())).send().await
                && (resp.status().is_success() || resp.status() == reqwest::StatusCode::UNAUTHORIZED)
            {
                return Ok(());
            }
            if Instant::now() > deadline {
                bail!("{} didn't answer /server/info within {timeout:?}", self.name);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Finds a free TCP port on localhost for a server under test.
///
/// The server binds the port only after this returns, so the port must stay free until then.
/// A port from `bind(0)` doesn't: it comes from the kernel's ephemeral range, which outgoing
/// connections and other servers started in parallel draw from too. A test whose server lost
/// its port talks to another test's server instead. So the ports come from below the ephemeral
/// range, and a process hands each one out once. The start depends on the process ID, so two
/// processes at once rarely try the same ports.
pub fn free_port() -> Result<u16> {
    use std::sync::atomic::{AtomicU32, Ordering};
    const LOW: u32 = 10000;
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let high = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|range| range.split_whitespace().next()?.parse::<u32>().ok())
        .filter(|&start| start > LOW + 1000)
        .unwrap_or(32768);
    let count = high - LOW;
    let start = std::process::id().wrapping_mul(7919) % count;
    for _ in 0..count {
        let offset = (start + NEXT.fetch_add(1, Ordering::Relaxed)) % count;
        let Ok(port) = u16::try_from(LOW + offset) else { continue };
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return Ok(port);
        }
    }
    bail!("no free port on 127.0.0.1 between {LOW} and {high}")
}

/// The repository, for the fixtures, scripts, and route table the conformance suite and
/// Orrery's tests share.
pub fn repo_root() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    root.canonicalize().unwrap_or(root)
}

/// The shared test data: `conformance/` in the repository.
pub fn conformance_dir() -> PathBuf {
    repo_root().join("conformance")
}

/// Moonraker's HTTP routes, by method name, from `conformance/http_routes.json`.
pub fn routes() -> Result<std::collections::HashMap<String, crate::client::Route>> {
    let path = conformance_dir().join("http_routes.json");
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))
}

/// Writes `config/moonraker.conf` from `conformance/fixtures/moonraker/base.conf`, for a
/// server on `port`, with `extra` merged in: a section in `extra` replaces the base section of
/// the same name.
pub fn write_moonraker_conf(data: &DataDir, port: u16, extra: Option<&str>) -> Result<()> {
    let base_path = conformance_dir().join("fixtures/moonraker/base.conf");
    let base = std::fs::read_to_string(&base_path).with_context(|| format!("reading {}", base_path.display()))?;
    let mut conf = base
        .replace("${port}", &port.to_string())
        .replace("${klippy_socket}", &data.klippy_socket().to_string_lossy())
        .replace("${data_path}", &data.path().to_string_lossy());
    if let Some(extra) = extra {
        conf = merge_conf(&conf, extra);
    }
    std::fs::write(data.path().join("config/moonraker.conf"), conf).context("writing moonraker.conf")
}
