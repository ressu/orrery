//! The fake Klippy, for a server under test: starting it from a script, and waiting for what
//! the server does with it.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use fake_klippy::{FakeKlippy, Script};
use serde_json::Value;

use crate::client::RpcClient;
use crate::matcher::{mismatches, short};
use crate::server::{DataDir, conformance_dir};

/// Objects the server must subscribe to before a test starts: `webhooks` for Klippy's state,
/// and `print_stats` for job tracking (history, job queue). Moonraker and Orrery report
/// `ready` slightly before they subscribe, and until then a change in Klippy reaches nobody.
const READY_SUBSCRIPTIONS: &[&str] = &["webhooks", "print_stats"];

/// Starts a fake Klippy on the data folder's Klippy socket, from the script
/// `conformance/klippy-scripts/<script>.yaml`, such as `ready`, with the data folder's
/// `gcodes/` as its SD card.
pub async fn start(data: &DataDir, script: &str) -> Result<FakeKlippy> {
    let path = conformance_dir().join(format!("klippy-scripts/{script}.yaml"));
    let mut script = Script::from_file(&path).with_context(|| format!("reading {}", path.display()))?;
    script.set_sdcard_path(&data.path().join("gcodes").to_string_lossy());
    FakeKlippy::start(data.klippy_socket(), script).await.context("starting the fake Klippy")
}

/// Waits up to `within` until the server, asked over `ws`, reports Klippy ready and, with a
/// fake Klippy, has subscribed to the objects tests need. Real Klipper's subscriptions can't be
/// seen, so the caller waits for those itself.
pub async fn wait_ready(ws: &RpcClient, fake: Option<&FakeKlippy>, within: Duration) -> Result<()> {
    let deadline = Instant::now() + within;
    loop {
        if let Ok(Ok(info)) = ws.call("server.info", None).await
            && info["klippy_state"] == "ready"
            && fake.is_none_or(|f| READY_SUBSCRIPTIONS.iter().all(|o| f.is_subscribed(o)))
        {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(anyhow!("Klippy not ready within {within:?}"));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Waits up to `within` until the fake Klippy has received a request matching `expected`,
/// such as `{"method": "gcode/script", "params": {"script": "G28"}}`.
pub async fn wait_request(fake: &FakeKlippy, expected: &Value, within: Duration) -> Result<()> {
    let deadline = Instant::now() + within;
    loop {
        let requests = fake.requests();
        if requests.iter().any(|r| mismatches(expected, r).is_empty()) {
            return Ok(());
        }
        if Instant::now() > deadline {
            let methods: Vec<&str> = requests.iter().map(|r| r["method"].as_str().unwrap_or("?")).collect();
            return Err(anyhow!("Klippy never got {} (got: {})", short(expected), methods.join(", ")));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
