//! End-to-end binary tests for `orrery-gpio` against a stand-in orrery Unix socket.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::mpsc;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn connects_reads_buttons_and_reports_warnings() {
    let dir = TempDir::new("orrery-gpio-test");
    let socket = dir.0.join("moonraker.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let (calls_tx, mut calls_rx) = mpsc::unbounded_channel::<(String, Value)>();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        loop {
            let mut buf = Vec::new();
            if reader.read_until(0x03, &mut buf).await.unwrap() == 0 {
                return;
            }
            buf.pop();
            let msg: Value = serde_json::from_slice(&buf).unwrap();
            let Some(method) = msg["method"].as_str() else { continue };
            let params = msg.get("params").cloned().unwrap_or_default();
            calls_tx.send((method.to_owned(), params.clone())).unwrap();
            let result = match method {
                "orrery.agent.config" => match params.get("section").and_then(Value::as_str) {
                    Some("button") => json!({"exists": true, "named": ["bad_pin", "missing_chip"]}),
                    Some("button bad_pin") => json!({"exists": true, "options": {"pin": "PA1"}}),
                    Some("button missing_chip") => json!({
                        "exists": true,
                        "options": {"pin": "^!gpiochip999/gpio1", "on_click": ["shutdown"], "long_press_time": "2.0"}
                    }),
                    _ => json!({"exists": false}),
                },
                _ => json!("ok"),
            };
            let mut reply = json!({"jsonrpc": "2.0", "result": result, "id": msg["id"]}).to_string().into_bytes();
            reply.push(0x03);
            writer.write_all(&reply).await.unwrap();
        }
    });

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_orrery-gpio"))
        .arg(&socket)
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let mut identified = false;
    let mut notifications_cleared = false;
    let mut warnings_sent = None;

    let deadline = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(deadline);
    while warnings_sent.is_none() {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for orrery-gpio startup"),
            msg = calls_rx.recv() => {
                let (method, params) = msg.expect("mock orrery channel closed");
                match method.as_str() {
                    "server.connection.identify" => {
                        assert_eq!(params["client_name"], "gpio");
                        assert_eq!(params["type"], "agent");
                        identified = true;
                    }
                    "orrery.agent.set_notifications" => {
                        assert_eq!(params["notifications"], json!([]));
                        notifications_cleared = true;
                    }
                    "orrery.agent.set_warnings" => {
                        warnings_sent = Some(params["warnings"].clone());
                    }
                    _ => {}
                }
            }
        }
    }

    assert!(identified);
    assert!(notifications_cleared);
    let warnings = warnings_sent.unwrap();
    let list = warnings.as_array().expect("warnings array");
    assert_eq!(list.len(), 2, "expected 2 button warnings, got {list:?}");
    assert!(list[0].as_str().unwrap().contains("Button bad_pin:"));
    assert!(list[1].as_str().unwrap().contains("Button missing_chip: can't open gpiochip999 line 1:"));

    // Ensure the process stays alive waiting on orrery even when all buttons failed to open.
    assert!(child.try_wait().unwrap().is_none());
}
