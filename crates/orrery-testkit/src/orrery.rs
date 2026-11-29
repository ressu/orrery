//! Orrery for a test: the built binary, run in a temporary data folder.
//!
//! ```ignore
//! let orrery = Orrery::new().orrery_toml("[server]\nconfig_edits = false\n").start().await;
//! let info = orrery.ws().await.call_ok("server.info", None).await;
//! ```

use std::path::PathBuf;
use std::process::Stdio;

use serde_json::{Map, Value};
use tokio::process::Command;

use crate::client::{HttpClient, RpcClient};
use crate::server::{DataDir, ServerProcess, free_port};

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
    files: Map<String, Value>,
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

    /// A file in the data folder, such as `gcodes/cube.gcode`.
    pub fn file(mut self, path: &str, content: &str) -> Self {
        self.files.insert(path.to_owned(), Value::String(content.to_owned()));
        self
    }

    /// Starts Orrery and waits until it answers. Panics if it doesn't.
    pub async fn start(self) -> Running {
        let data = DataDir::create_in(&std::env::temp_dir(), "orrery test").expect("making a data folder");
        let port = free_port().expect("finding a free port");
        let conf = BASE_CONF
            .replace("${port}", &port.to_string())
            .replace("${klippy_socket}", &data.klippy_socket().to_string_lossy());
        std::fs::write(data.path().join("config/moonraker.conf"), conf).expect("writing moonraker.conf");
        if let Some(toml) = &self.orrery_toml {
            std::fs::write(data.path().join("config/orrery.toml"), toml).expect("writing orrery.toml");
        }
        data.write_files(&self.files).expect("writing the test's files");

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
        Running { server, data: Some(data) }
    }
}

/// A running Orrery. Stopped when dropped. If the test failed, its data folder, with Orrery's
/// log, is kept, and the test's output says where.
pub struct Running {
    server: ServerProcess,
    data: Option<DataDir>,
}

impl Running {
    /// A new websocket connection.
    pub async fn ws(&self) -> RpcClient {
        RpcClient::connect(&self.server.ws_url()).await.expect("connecting to the websocket")
    }

    /// An HTTP client. Its routes are empty: it sends the requests a test spells out.
    pub fn http(&self) -> HttpClient {
        HttpClient::new(self.server.base_url(), Default::default())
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
