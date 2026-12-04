//! End-to-end binary tests for `orrery-lighting` against a stand-in orrery Unix socket and a
//! stand-in WLED HTTP server.

use std::net::SocketAddr;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::mpsc;

struct MockWled {
    addr: SocketAddr,
    states_rx: mpsc::UnboundedReceiver<Value>,
}

impl MockWled {
    async fn start(led_count: u16, effects: Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (states_tx, states_rx) = mpsc::unbounded_channel();

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { return };
                let effects = effects.clone();
                let states_tx = states_tx.clone();
                tokio::spawn(async move {
                    loop {
                        let Some((method, path, body)) = read_http_request(&mut stream).await else {
                            return;
                        };
                        let (status, resp_body) = match (method.as_str(), path.as_str()) {
                            ("GET", "/json/info") => (
                                "200 OK",
                                json!({"ver": "0.15.1", "leds": {"count": led_count, "maxseg": 16}}).to_string(),
                            ),
                            ("GET", "/json/eff") => ("200 OK", effects.to_string()),
                            ("GET", "/json/pal") => ("200 OK", json!(["Default", "Lava"]).to_string()),
                            ("POST", "/json/state") => {
                                let parsed: Value = serde_json::from_slice(&body).unwrap();
                                let _ = states_tx.send(parsed);
                                ("200 OK", json!({"success": true}).to_string())
                            }
                            _ => ("404 Not Found", "{}".into()),
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{resp_body}",
                            resp_body.len()
                        );
                        if stream.write_all(resp.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        Self { addr, states_rx }
    }

    async fn next_state(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(10), self.states_rx.recv())
            .await
            .expect("timed out waiting for POST /json/state")
            .expect("mock WLED channel closed")
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut header_bytes = Vec::new();
    let mut buf = [0u8; 1];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return None,
            Ok(_) => {
                header_bytes.push(buf[0]);
                if header_bytes.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
        }
    }
    let header_str = String::from_utf8_lossy(&header_bytes);
    let mut lines = header_str.lines();
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        stream.read_exact(&mut body).await.ok()?;
    }
    Some((method, path, body))
}

async fn send_rpc(writer: &mut tokio::net::unix::OwnedWriteHalf, msg: Value) {
    let mut bytes = msg.to_string().into_bytes();
    bytes.push(0x03);
    writer.write_all(&bytes).await.unwrap();
}

#[tokio::test]
async fn deploys_thermometer_updates_on_status_and_resets_on_disconnect() {
    let mut wled = MockWled::start(20, json!(["Solid", "Blink", "Percent"])).await;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("moonraker.sock");
    let listener = UnixListener::bind(&socket).unwrap();

    let (notify_tx, mut notify_rx) = mpsc::unbounded_channel::<Value>();
    let (subscribed_tx, mut subscribed_rx) = mpsc::unbounded_channel::<Value>();
    let wled_host = wled.addr.to_string();

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let mut buf = Vec::new();
        loop {
            tokio::select! {
                n = reader.read_until(0x03, &mut buf) => {
                    if n.unwrap() == 0 {
                        return;
                    }
                    buf.pop();
                    let msg: Value = serde_json::from_slice(&buf).unwrap();
                    buf.clear();
                    let Some(method) = msg["method"].as_str() else { continue };
                    let params = msg.get("params").cloned().unwrap_or_default();
                    let mut subscribed = None;
                    let result = match method {
                        "orrery.agent.config" => match params.get("section").and_then(Value::as_str) {
                            Some("lighting controller") => json!({
                                "exists": true,
                                "options": {
                                    "case": {
                                        "host": wled_host,
                                        "segments": { "bed": [0, 10] }
                                    }
                                }
                            }),
                            Some("lighting animation") => json!({
                                "exists": true,
                                "options": {
                                    "bed_thermometer": {
                                        "target": "case.bed",
                                        "type": "thermometer",
                                        "heater": "heater_bed",
                                        "min_temp": 25.0,
                                        "max_temp": 70.0,
                                        "colors": ["#0000ff", "#ff0000"],
                                        "brightness": 50
                                    }
                                }
                            }),
                            _ => json!({"exists": false}),
                        },
                        "server.info" => json!({"klippy_state": "ready"}),
                        "printer.objects.query" => json!({
                            "status": {
                                "heaters": {
                                    "available_heaters": ["heater_bed"],
                                    "available_sensors": ["heater_bed"],
                                    "available_monitors": []
                                }
                            }
                        }),
                        "printer.objects.subscribe" => {
                            subscribed = Some(params);
                            json!({"status": {"heater_bed": {"temperature": 25.0, "target": 60.0}}})
                        }
                        _ => json!("ok"),
                    };
                    send_rpc(&mut writer, json!({"jsonrpc": "2.0", "result": result, "id": msg["id"]})).await;
                    if let Some(params) = subscribed {
                        let _ = subscribed_tx.send(params);
                    }
                }
                Some(notification) = notify_rx.recv() => {
                    send_rpc(&mut writer, notification).await;
                }
            }
        }
    });

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_orrery-lighting"))
        .arg(&socket)
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    // 1. Initial RAM deployment sets segment 0 to 0% at 25°C via `seg[].i` range syntax.
    let initial = wled.next_state().await;
    assert_eq!(initial["on"], true);
    assert_eq!(initial["bri"], 255);
    assert!(initial.get("psave").is_none());
    assert_eq!(initial["seg"][0]["id"], 0);
    assert_eq!(initial["seg"][0]["n"], "bed_thermometer");
    assert_eq!(initial["seg"][0]["start"], 0);
    assert_eq!(initial["seg"][0]["stop"], 10);
    assert_eq!(initial["seg"][0]["fx"], 0);
    assert_eq!(initial["seg"][0]["pal"], 0);
    assert_eq!(initial["seg"][0]["bri"], 128);
    assert_eq!(initial["seg"][0]["i"], json!([0, 10, [0, 0, 20]]));

    // Ensure Klipper heater subscription happened.
    let sub = tokio::time::timeout(Duration::from_secs(5), subscribed_rx.recv())
        .await
        .expect("timed out waiting for objects.subscribe")
        .unwrap();
    assert_eq!(sub["objects"]["heater_bed"], json!(["temperature", "target"]));

    // 2. Heater rises to midpoint (47.5°C -> 50% fill, purple [128, 0, 128]).
    notify_tx
        .send(json!({
            "jsonrpc": "2.0",
            "method": "notify_status_update",
            "params": [{"heater_bed": {"temperature": 47.5}}, 1.0]
        }))
        .unwrap();
    let heated = wled.next_state().await;
    assert_eq!(heated["seg"][0]["id"], 0);
    assert_eq!(heated["seg"][0]["i"], json!([0, 5, [128, 0, 128], 5, 10, [0, 0, 20]]));

    // 3. Klippy disconnects -> resets thermometer to 0%.
    notify_tx
        .send(json!({
            "jsonrpc": "2.0",
            "method": "notify_klippy_disconnected",
            "params": []
        }))
        .unwrap();
    let reset = wled.next_state().await;
    assert_eq!(reset["seg"][0]["id"], 0);
    assert_eq!(reset["seg"][0]["i"], json!([0, 10, [0, 0, 20]]));

    assert!(child.try_wait().unwrap().is_none());
}

#[tokio::test]
async fn switches_states_by_priority_and_accepts_remote_method_overrides() {
    let mut wled = MockWled::start(10, json!(["Solid", "Blink", "Breathe", "Scanner"])).await;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("moonraker.sock");
    let config_path = dir.path().join("leds.toml");
    std::fs::write(
        &config_path,
        format!(
            r##"
[lighting.controller.case]
host = "{}"

[lighting.animation.standby]
target = "case"
type = "solid"
color = "#0044ff"

[lighting.animation.print_progress]
target = "case"
type = "progress"
colors = ["#0066ff", "#00cc66"]

[lighting.animation.meshing_scan]
target = "case"
type = "scanner"
color = "#ff00aa"
dual = true

[lighting.state.meshing]
priority = 70
animations = ["meshing_scan"]

[lighting.state.printing]
priority = 50
animations = ["print_progress"]

[lighting.state.ready]
priority = 10
animations = ["standby"]
"##,
            wled.addr
        ),
    )
    .unwrap();

    let listener = UnixListener::bind(&socket).unwrap();
    let (notify_tx, mut notify_rx) = mpsc::unbounded_channel::<Value>();
    let (remote_tx, mut remote_rx) = mpsc::unbounded_channel::<String>();

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let mut buf = Vec::new();
        loop {
            tokio::select! {
                n = reader.read_until(0x03, &mut buf) => {
                    if n.unwrap() == 0 {
                        return;
                    }
                    buf.pop();
                    let msg: Value = serde_json::from_slice(&buf).unwrap();
                    buf.clear();
                    let Some(method) = msg["method"].as_str() else { continue };
                    let params = msg.get("params").cloned().unwrap_or_default();
                    let result = match method {
                        "connection.register_remote_method" => {
                            if let Some(m) = params["method_name"].as_str() {
                                let _ = remote_tx.send(m.to_owned());
                            }
                            json!("ok")
                        }
                        "server.info" => json!({"klippy_state": "ready"}),
                        "printer.objects.subscribe" => json!({
                            "status": {
                                "idle_timeout": {"state": "Ready"},
                                "print_stats": {"state": "standby"},
                                "virtual_sdcard": {"progress": 0.0}
                            }
                        }),
                        _ => json!("ok"),
                    };
                    send_rpc(&mut writer, json!({"jsonrpc": "2.0", "result": result, "id": msg["id"]})).await;
                }
                Some(notification) = notify_rx.recv() => {
                    send_rpc(&mut writer, notification).await;
                }
            }
        }
    });

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_orrery-lighting"))
        .arg("--config")
        .arg(&config_path)
        .arg(&socket)
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    // Wait for remote method registrations.
    let mut registered = Vec::new();
    for _ in 0..2 {
        let m = tokio::time::timeout(Duration::from_secs(5), remote_rx.recv()).await.unwrap().unwrap();
        registered.push(m);
    }
    assert!(registered.contains(&"lighting_set_state".to_owned()));
    assert!(registered.contains(&"lighting_clear_state".to_owned()));

    // Initial deploy has no state yet -> 0 segments, then ready arrives -> Solid [0, 68, 255].
    let mut state = wled.next_state().await;
    if state["seg"][0]["n"] != "standby" {
        state = wled.next_state().await;
    }
    assert_eq!(state["seg"][0]["n"], "standby");
    assert_eq!(state["seg"][0]["fx"], 0);
    assert_eq!(state["seg"][0]["col"][0], json!([0, 68, 255]));

    // Printing starts at 40% progress -> progress bar (4 LEDs lit).
    notify_tx
        .send(json!({
            "jsonrpc": "2.0",
            "method": "notify_status_update",
            "params": [{"print_stats": {"state": "printing"}, "virtual_sdcard": {"progress": 0.4}}, 1.0]
        }))
        .unwrap();
    let printing = wled.next_state().await;
    assert_eq!(printing["seg"][0]["n"], "print_progress");
    assert_eq!(printing["seg"][0]["i"][0], 0);
    assert_eq!(printing["seg"][0]["i"][1], 4);

    // Macro calls lighting_set_state(state="meshing") -> priority 70 overrides printing (50).
    notify_tx
        .send(json!({
            "jsonrpc": "2.0",
            "method": "lighting_set_state",
            "params": {"state": "meshing"}
        }))
        .unwrap();
    let meshing = wled.next_state().await;
    assert_eq!(meshing["seg"][0]["n"], "meshing_scan");
    assert_eq!(meshing["seg"][0]["fx"], 3); // Scanner
    assert_eq!(meshing["seg"][0]["o1"], true); // dual = true

    // Macro calls lighting_clear_state(state="meshing") -> falls back to print_progress.
    notify_tx
        .send(json!({
            "jsonrpc": "2.0",
            "method": "lighting_clear_state",
            "params": {"state": "meshing"}
        }))
        .unwrap();
    let restored = wled.next_state().await;
    assert_eq!(restored["seg"][0]["n"], "print_progress");

    assert!(child.try_wait().unwrap().is_none());
}

#[tokio::test]
async fn reads_standalone_config_file_and_reports_warnings() {
    let mut wled = MockWled::start(12, json!(["Solid", "Percent"])).await;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("moonraker.sock");
    let config_path = dir.path().join("leds.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
[lighting.controller.strip]
host = "{}"

[lighting.animation.missing_heater]
target = "strip"
type = "thermometer"
heater = "nonexistent_heater"
"#,
            wled.addr
        ),
    )
    .unwrap();

    let listener = UnixListener::bind(&socket).unwrap();
    let (warnings_tx, mut warnings_rx) = mpsc::unbounded_channel::<Vec<String>>();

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
            let result = match method {
                "orrery.agent.config" => panic!("--config must not request orrery.agent.config"),
                "orrery.agent.set_warnings" => {
                    let list: Vec<String> = params["warnings"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect();
                    let _ = warnings_tx.send(list);
                    json!("ok")
                }
                "server.info" => json!({"klippy_state": "ready"}),
                "printer.objects.query" => json!({
                    "status": {
                        "heaters": {
                            "available_heaters": ["heater_bed"],
                            "available_sensors": ["heater_bed"],
                            "available_monitors": []
                        }
                    }
                }),
                _ => json!("ok"),
            };
            send_rpc(&mut writer, json!({"jsonrpc": "2.0", "result": result, "id": msg["id"]})).await;
        }
    });

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_orrery-lighting"))
        .arg("--config")
        .arg(&config_path)
        .arg(&socket)
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    // Whole-controller target resolves to [0, 12) from /json/info.
    let deployed = wled.next_state().await;
    assert_eq!(deployed["seg"][0]["start"], 0);
    assert_eq!(deployed["seg"][0]["stop"], 12);
    assert_eq!(deployed["seg"][0]["fx"], 0);

    // Wait for the unknown-heater warning to be reported.
    let deadline = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for unknown-heater warning"),
            Some(list) = warnings_rx.recv() => {
                if list.iter().any(|w| w.contains("nonexistent_heater")) {
                    break;
                }
            }
        }
    }

    assert!(child.try_wait().unwrap().is_none());
}

#[tokio::test]
async fn cli_preview_and_list_effects_work_without_orrery() {
    let mut wled = MockWled::start(7, json!(["Solid", "Blink", "Breathe", "Scanner"])).await;
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("leds.toml");
    std::fs::write(
        &config_path,
        format!(
            r##"
[lighting.controller.pumpkin]
host = "{}"

[lighting.animation.bed_temp]
target = "pumpkin"
type = "thermometer"
heater = "heater_bed"
colors = ["#0066ff", "#ff2200"]

[lighting.animation.mesh_scan]
target = "pumpkin"
type = "scanner"
color = "#ff00aa"
dual = true

[lighting.state.meshing]
animations = ["mesh_scan"]
"##,
            wled.addr
        ),
    )
    .unwrap();

    // 1. list-effects prints the controller's effects and palettes.
    let list_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_orrery-lighting"))
        .args(["list-effects", "--host", &wled.addr.to_string()])
        .output()
        .await
        .unwrap();
    assert!(list_out.status.success(), "{}", String::from_utf8_lossy(&list_out.stderr));
    let stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(stdout.contains("Scanner"));
    assert!(stdout.contains("Lava"));

    // 2. preview --animation bed_temp --percent 50 deploys 50% (3 full + 1 50% edge LED on 7 LEDs) and exits.
    let prev_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_orrery-lighting"))
        .arg("preview")
        .arg("--config")
        .arg(&config_path)
        .args(["--animation", "bed_temp", "--percent", "50"])
        .output()
        .await
        .unwrap();
    assert!(prev_out.status.success(), "{}", String::from_utf8_lossy(&prev_out.stderr));
    let bar = wled.next_state().await;
    assert_eq!(bar["seg"][0]["i"][0], 0);
    assert_eq!(bar["seg"][0]["i"][1], 3);
    assert_eq!(bar["seg"][0]["i"][3], 3);
    assert_eq!(bar["seg"][0]["i"][4], 4);

    // 3. preview --state meshing deploys Scanner and exits.
    let state_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_orrery-lighting"))
        .arg("preview")
        .arg("--config")
        .arg(&config_path)
        .args(["--state", "meshing"])
        .output()
        .await
        .unwrap();
    assert!(state_out.status.success(), "{}", String::from_utf8_lossy(&state_out.stderr));
    let scan = wled.next_state().await;
    assert_eq!(scan["seg"][0]["fx"], 3);
    assert_eq!(scan["seg"][0]["o1"], true);
}
