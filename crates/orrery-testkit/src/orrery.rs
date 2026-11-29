//! Orrery for a test: the built binary, run in a temporary data folder.
//!
//! ```ignore
//! let orrery = Orrery::new().orrery_toml("[server]\nconfig_edits = false\n").start().await;
//! let info = orrery.ws().await.call_ok("server.info", None).await;
//! ```

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use fake_klippy::{FakeKlippy, Script};
use serde_json::{Map, Value};
use tokio::process::Command;

use crate::client::{Client, HttpClient, Route, RpcClient, Transport};
use crate::server::{DataDir, ServerProcess, free_port, merge_conf};

/// The `moonraker.conf` every test starts from: a port, the Klippy socket, and trust for the
/// test's own connections. Tests about authorization set `[authorization]` in `orrery.toml`.
const BASE_CONF: &str = "\
[server]
host: 127.0.0.1
port: ${port}
klippy_uds_address: ${klippy_socket}

[machine]
provider: none

[authorization]
trusted_clients:
  127.0.0.0/8

[announcements]
enable_moonlight: False
";

/// What Orrery starts with. [`start`](Self::start) runs it.
#[derive(Default)]
pub struct Orrery {
    orrery_toml: Option<String>,
    moonraker_conf: Option<String>,
    files: Map<String, Value>,
    klippy: Option<String>,
}

impl Orrery {
    pub fn new() -> Self {
        Self::default()
    }

    /// The contents of `config/orrery.toml`.
    pub fn orrery_toml(mut self, toml: &str) -> Self {
        self.orrery_toml = Some(toml.to_owned());
        self
    }

    /// Sections for `moonraker.conf`. A section replaces the base config's section of the same
    /// name, such as `[authorization]`.
    pub fn moonraker_conf(mut self, conf: &str) -> Self {
        self.moonraker_conf = Some(conf.to_owned());
        self
    }

    /// A fake Klippy, from the script `conformance/klippy-scripts/<script>.yaml`, such as
    /// `ready`. [`start`](Self::start) then waits until Orrery reports Klippy ready.
    pub fn klippy(mut self, script: &str) -> Self {
        self.klippy = Some(script.to_owned());
        self
    }

    /// A file in the data folder, such as `gcodes/cube.gcode`.
    pub fn file(mut self, path: &str, content: &str) -> Self {
        self.files.insert(path.to_owned(), Value::String(content.to_owned()));
        self
    }

    /// Starts Orrery and waits until it answers. Panics if it doesn't.
    pub async fn start(self) -> Running {
        let data = DataDir::create_in(&std::env::temp_dir(), "orrery test").expect("making a data folder");
        let port = free_port().expect("finding a free port");
        let mut conf = BASE_CONF
            .replace("${port}", &port.to_string())
            .replace("${klippy_socket}", &data.klippy_socket().to_string_lossy());
        if let Some(extra) = &self.moonraker_conf {
            conf = merge_conf(&conf, extra);
        }
        std::fs::write(data.path().join("config/moonraker.conf"), conf).expect("writing moonraker.conf");
        if let Some(toml) = &self.orrery_toml {
            std::fs::write(data.path().join("config/orrery.toml"), toml).expect("writing orrery.toml");
        }
        data.write_files(&self.files).expect("writing the test's files");
        let klippy = match &self.klippy {
            Some(name) => {
                let path = repo_root().join(format!("conformance/klippy-scripts/{name}.yaml"));
                let mut script =
                    Script::from_file(&path).unwrap_or_else(|e| panic!("reading {}: {e:#}", path.display()));
                script.set_sdcard_path(&data.path().join("gcodes").to_string_lossy());
                Some(FakeKlippy::start(data.klippy_socket(), script).await.expect("starting the fake Klippy"))
            }
            None => None,
        };

        let log = std::fs::File::create(data.path().join("logs/stdout.log")).expect("making stdout.log");
        let mut cmd = Command::new(orrery_bin());
        cmd.arg("-d")
            .arg(data.path())
            .env("TMPDIR", data.path().join("tmp"))
            .stdout(Stdio::from(log.try_clone().expect("copying the log handle")))
            .stderr(Stdio::from(log));
        let server = match ServerProcess::start(cmd, "orrery", port).await {
            Ok(server) => server,
            Err(e) => {
                let path = data.dir.keep();
                panic!("{e:#}; its data folder is kept: {}", path.display());
            }
        };
        let running = Running { server, klippy, data: Some(data) };
        if running.klippy.is_some() {
            running.wait_klippy_ready().await;
        }
        running
    }
}

/// Objects Orrery must subscribe to before a test starts: `webhooks` for Klippy's state and
/// `print_stats` for job tracking. Orrery reports `ready` slightly before it subscribes, and
/// until then a change in Klippy reaches nobody.
const READY_SUBSCRIPTIONS: &[&str] = &["webhooks", "print_stats"];

/// A running Orrery. Stopped when dropped. If the test failed, its data folder, with Orrery's
/// log, is kept, and the test's output says where.
pub struct Running {
    server: ServerProcess,
    klippy: Option<FakeKlippy>,
    data: Option<DataDir>,
}

impl Running {
    /// A new websocket connection.
    pub async fn ws(&self) -> RpcClient {
        RpcClient::connect(&self.server.ws_url()).await.expect("connecting to the websocket")
    }

    /// A new connection to the unix socket, `comms/moonraker.sock`.
    pub async fn unix(&self) -> RpcClient {
        RpcClient::connect_unix(&self.data_path().join("comms/moonraker.sock"))
            .await
            .expect("connecting to the unix socket")
    }

    /// An HTTP client. It calls methods by name with Moonraker's routes, from
    /// `conformance/http_routes.json`, and sends the requests a test spells out.
    pub fn http(&self) -> HttpClient {
        HttpClient::new(self.server.base_url(), routes())
    }

    /// A test agent: a connection over the unix socket that identifies as the agent `name`,
    /// such as one `[agent.<name>]` sets up with `command = false`. It answers the calls Orrery
    /// relays to it with `replies`, by method name: `{"status": {"result": {"ok": true}}}`. A
    /// call to a method with no reply gets a -32601 error. Each call it gets is also kept as a
    /// notification, for [`RpcClient::expect_notification`].
    pub async fn agent(&self, name: &str, replies: Value) -> RpcClient {
        self.agent_via(Transport::Unix, name, replies).await
    }

    /// A test agent, as [`agent`](Self::agent) makes, that connects over the websocket or the
    /// unix socket.
    pub async fn agent_via(&self, transport: Transport, name: &str, replies: Value) -> RpcClient {
        let Value::Object(replies) = replies else { panic!("an agent's replies are an object") };
        let agent = match transport {
            Transport::Ws => self.ws().await,
            Transport::Unix => self.unix().await,
            Transport::Http => panic!("an agent connects over the websocket or the unix socket"),
        };
        agent.set_replies(replies);
        let identify = serde_json::json!({
            "client_name": name,
            "version": "0.1",
            "type": "agent",
            "url": "https://example.invalid",
        });
        agent.call_ok("server.connection.identify", Some(identify)).await;
        agent
    }

    /// A new connection over `transport`.
    pub async fn client(&self, transport: Transport) -> Client {
        match transport {
            Transport::Ws => Client::Ws(self.ws().await),
            Transport::Http => Client::Http(self.http()),
            Transport::Unix => Client::Unix(self.unix().await),
        }
    }

    /// The fake Klippy, when the test asked for one.
    pub fn klippy(&self) -> &FakeKlippy {
        self.klippy.as_ref().expect("the test starts Orrery with a fake Klippy")
    }

    /// Uploads `content` as `name` to `/server/files/upload`, with the form fields `form`, such
    /// as `{"path": "a b"}`.
    pub async fn upload(&self, name: &str, content: &[u8], form: Value) -> crate::client::Outcome {
        let Value::Object(form) = form else { panic!("the form is an object") };
        self.http().upload("/server/files/upload", name, content.to_vec(), &form).await.expect("uploading")
    }

    /// Downloads `path` from `/server/files/`, such as `gcodes/cube.gcode?content=original`.
    pub async fn download(&self, path: &str) -> crate::client::Download {
        self.http().download(path, &[]).await.expect("downloading")
    }

    /// Waits up to `within` until the fake Klippy has received a request matching `expected`,
    /// such as `{"method": "gcode/script", "params": {"script": "G28"}}`.
    pub async fn expect_klippy_request(&self, expected: Value, within: Duration) {
        let deadline = Instant::now() + within;
        loop {
            let requests = self.klippy().requests();
            if requests.iter().any(|r| crate::matcher::mismatches(&expected, r).is_empty()) {
                return;
            }
            if Instant::now() > deadline {
                let methods: Vec<&str> = requests.iter().map(|r| r["method"].as_str().unwrap_or("?")).collect();
                panic!("Klippy never got {} (got: {})", crate::matcher::short(&expected), methods.join(", "));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn wait_klippy_ready(&self) {
        let ws = self.ws().await;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(Ok(info)) = ws.call("server.info", None).await
                && info["klippy_state"] == "ready"
                && READY_SUBSCRIPTIONS.iter().all(|o| self.klippy().is_subscribed(o))
            {
                return;
            }
            assert!(Instant::now() < deadline, "Orrery didn't report Klippy ready within 20 s");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The data folder.
    pub fn data_path(&self) -> PathBuf {
        self.data.as_ref().expect("the data folder").path().to_path_buf()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Some(data) = self.data.take()
        {
            let path = data.dir.keep();
            eprintln!("Orrery's data folder is kept: {}", path.display());
        }
    }
}

/// The repository, for the fixtures the conformance suite and these tests share.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A file from `conformance/fixtures/files`, such as `cura_cube.ufp`.
pub fn fixture(name: &str) -> Vec<u8> {
    let path = repo_root().join("conformance/fixtures/files").join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

/// Moonraker's HTTP routes, by method name.
fn routes() -> HashMap<String, Route> {
    let path = repo_root().join("conformance/http_routes.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

/// The `orrery` binary: `$ORRERY_BIN`, or else the one Cargo built beside the running test,
/// which `cargo test --workspace` builds before it runs any test.
pub fn orrery_bin() -> PathBuf {
    if let Some(bin) = std::env::var_os("ORRERY_BIN") {
        return bin.into();
    }
    let exe = std::env::current_exe().expect("finding the test executable");
    let mut dir = exe.parent().expect("the test executable's folder").to_path_buf();
    // Integration tests run from target/<profile>/deps.
    if dir.ends_with("deps") {
        dir.pop();
    }
    let bin = dir.join("orrery");
    assert!(bin.exists(), "{} not found; run `cargo build -p orrery` or set ORRERY_BIN", bin.display());
    bin
}
