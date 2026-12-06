//! End-to-end binary tests for `orrery-lighting` against a stand-in orrery Unix socket and a
//! stand-in WLED HTTP server.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::mpsc;

struct MockWled {
    addr: SocketAddr,
    states_rx: mpsc::UnboundedReceiver<Value>,
    cfgs_rx: mpsc::UnboundedReceiver<Value>,
}

impl MockWled {
    async fn start(led_count: u16, effects: Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (states_tx, states_rx) = mpsc::unbounded_channel();
        let (cfgs_tx, cfgs_rx) = mpsc::unbounded_channel();
        let presets = Arc::new(Mutex::new(json!({})));
        let bootps = Arc::new(Mutex::new(0u16));

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { return };
                let effects = effects.clone();
                let states_tx = states_tx.clone();
                let cfgs_tx = cfgs_tx.clone();
                let presets = presets.clone();
                let bootps = bootps.clone();
                tokio::spawn(async move {
                    loop {
                        let Some((method, path, body)) = read_http_request(&mut stream).await else {
                            return;
                        };
                        let (status, resp_body) = match (method.as_str(), path.as_str()) {
                            ("GET", "/json/info") => {
                                let bp = *bootps.lock().unwrap();
                                (
                                    "200 OK",
                                    json!({"ver": "0.15.1", "leds": {"count": led_count, "maxseg": 16, "bootps": bp}})
                                        .to_string(),
                                )
                            }
                            ("GET", "/json/eff") => ("200 OK", effects.to_string()),
                            ("GET", "/json/pal") => ("200 OK", json!(["Default", "Lava"]).to_string()),
                            ("GET", "/presets.json") => ("200 OK", presets.lock().unwrap().to_string()),
                            ("POST", "/json/state") => {
                                let parsed: Value = serde_json::from_slice(&body).unwrap();
                                if let Some(slot) = parsed.get("psave").and_then(Value::as_u64) {
                                    let name = parsed.get("n").and_then(Value::as_str).unwrap_or("");
                                    presets
                                        .lock()
                                        .unwrap()
                                        .as_object_mut()
                                        .unwrap()
                                        .insert(slot.to_string(), json!({"n": name}));
                                }
                                let _ = states_tx.send(parsed);
                                ("200 OK", json!({"success": true}).to_string())
                            }
                            ("POST", "/json/cfg") => {
                                let parsed: Value = serde_json::from_slice(&body).unwrap();
                                if let Some(ps) = parsed["def"]["ps"].as_u64() {
                                    *bootps.lock().unwrap() = ps as u16;
                                }
                                let _ = cfgs_tx.send(parsed);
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

        Self { addr, states_rx, cfgs_rx }
    }

    async fn next_state(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(10), self.states_rx.recv())
            .await
            .expect("timed out waiting for POST /json/state")
            .expect("mock WLED channel closed")
    }

    async fn next_cfg(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(10), self.cfgs_rx.recv())
            .await
            .expect("timed out waiting for POST /json/cfg")
            .expect("mock WLED cfg channel closed")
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
async fn deploys_thermometer_scene_updates_on_status_and_resets_on_disconnect() {
    let mut wled = MockWled::start(20, json!(["Solid", "Blink"])).await;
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
                                        "type": "thermometer",
                                        "heater": "heater_bed",
                                        "min_temp": 25.0,
                                        "max_temp": 70.0,
                                        "colors": ["#0000ff", "#ff0000"],
                                        "brightness": 50
                                    }
                                }
                            }),
                            Some("lighting scene") => json!({
                                "exists": true,
                                "options": {
                                    "heating": {
                                        "on": ["ready", "heating[heater_bed]", "disconnected"],
                                        "case.bed": "bed_thermometer"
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
                            json!({
                                "status": {
                                    "idle_timeout": {"state": "Ready"},
                                    "heater_bed": {"temperature": 25.0, "target": 60.0}
                                }
                            })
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

    // 1. Initial RAM deployment sets segment 0 to 0% at 25°C via `seg[].i`.
    let initial = wled.next_state().await;
    assert_eq!(initial["on"], true);
    assert_eq!(initial["bri"], 255);
    assert!(initial.get("psave").is_none());
    assert_eq!(initial["seg"][0]["id"], 0);
    assert_eq!(initial["seg"][0]["n"], "bed_thermometer");
    assert_eq!(initial["seg"][0]["start"], 0);
    assert_eq!(initial["seg"][0]["stop"], 10);
    assert_eq!(initial["seg"][0]["bri"], 128);
    assert_eq!(initial["seg"][0]["i"], json!([0, 10, [0, 0, 38]]));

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
    assert_eq!(heated["seg"][0]["i"], json!([0, 5, [128, 0, 128], 5, 10, [0, 0, 38]]));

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
    assert_eq!(reset["seg"][0]["i"], json!([0, 10, [0, 0, 38]]));

    assert!(child.try_wait().unwrap().is_none());
}
#[tokio::test]
async fn sparse_scenes_auto_triggers_timers_and_remote_macro_work() {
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
segments = {{ bar = [0, 8], nozzle = [8, 10] }}

[lighting.animation.soft_glow]
type = "breathe"
color = "#0044ff"

[lighting.scene.ready]
on = "ready"
brightness = 60
"case.bar" = "soft_glow"
"case.nozzle" = {{ type = "solid", color = "#ffffff", brightness = 50 }}

[lighting.scene.meshing]
"case.bar" = {{ type = "scanner", color = "#ff00aa", dual = true }}

[lighting.scene.complete]
on = "complete"
duration = 1.0
next = "ready"
"case.bar" = {{ type = "solid", color = "#00cc66", brightness = 40 }}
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

    let mut registered = Vec::new();
    for _ in 0..2 {
        let m = tokio::time::timeout(Duration::from_secs(5), remote_rx.recv()).await.unwrap().unwrap();
        registered.push(m);
    }
    assert!(registered.contains(&"lighting_scene".to_owned()));
    assert!(registered.contains(&"lighting_cancel_timer".to_owned()));

    // 1. Ready scene sets both case.bar (Breathe, bri 60%) and case.nozzle (Solid, bri 50%).
    let mut ready = wled.next_state().await;
    if ready["seg"].as_array().is_some_and(|a| a.is_empty()) {
        ready = wled.next_state().await;
    }
    assert_eq!(ready["seg"][0]["n"], "soft_glow");
    assert_eq!(ready["seg"][0]["fx"], 2); // Breathe
    assert_eq!(ready["seg"][0]["bri"], 153); // 60%
    assert_eq!(ready["seg"][1]["bri"], 128); // 50%

    // 2. Macro triggers sparse `meshing` scene -> only case.bar changes to Scanner; case.nozzle stays!
    notify_tx
        .send(json!({
            "jsonrpc": "2.0",
            "method": "lighting_scene",
            "params": {"scene": "meshing"}
        }))
        .unwrap();
    let meshing = wled.next_state().await;
    assert_eq!(meshing["seg"][0]["fx"], 3); // Scanner
    assert_eq!(meshing["seg"][0]["o1"], true);
    assert_eq!(meshing["seg"][1]["bri"], 128); // nozzle still intact

    // 3. Print finishes (`complete` trigger) -> green for 0.3s, then auto-transitions to `ready`!
    notify_tx
        .send(json!({
            "jsonrpc": "2.0",
            "method": "notify_status_update",
            "params": [{"print_stats": {"state": "complete"}}, 1.0]
        }))
        .unwrap();
    let complete = wled.next_state().await;
    assert_eq!(complete["seg"][0]["fx"], 0); // Solid
    assert_eq!(complete["seg"][0]["col"][0], json!([0, 204, 102]));

    let after_timer = wled.next_state().await;
    assert_eq!(after_timer["seg"][0]["n"], "soft_glow");
    assert_eq!(after_timer["seg"][0]["fx"], 2); // back to Breathe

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
type = "thermometer"
heater = "heater_bed"
colors = ["#0066ff", "#ff2200"]

[lighting.scene.meshing]
"pumpkin" = {{ type = "scanner", color = "#ff00aa", dual = true }}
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

    // 2. preview --animation bed_temp --percent 50 deploys 50% (3 full + 1 50% edge LED on 7 LEDs).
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

    // 3. preview --scene meshing deploys Scanner and exits.
    let scene_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_orrery-lighting"))
        .arg("preview")
        .arg("--config")
        .arg(&config_path)
        .args(["--scene", "meshing"])
        .output()
        .await
        .unwrap();
    assert!(scene_out.status.success(), "{}", String::from_utf8_lossy(&scene_out.stderr));
    let scan = wled.next_state().await;
    assert_eq!(scan["seg"][0]["fx"], 3);
    assert_eq!(scan["seg"][0]["o1"], true);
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
            r##"
[lighting.controller.strip]
host = "{}"

[lighting.scene.always]
on = ["ready", "disconnected"]
"strip" = {{ type = "thermometer", heater = "nonexistent_heater" }}
"##,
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
                "printer.objects.subscribe" => json!({
                    "status": {
                        "idle_timeout": {"state": "Ready"}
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
    assert_eq!(deployed["seg"][0]["i"][0], 0);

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
async fn saves_preset_only_when_hash_changes_and_sets_autoboot() {
    let mut wled = MockWled::start(10, json!(["Solid"])).await;
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("leds.toml");
    std::fs::write(
        &config_path,
        format!(
            r##"
[lighting.controller.case]
host = "{}"
preset_slot = 1
preset_scene = "boot_glow"

[lighting.scene.boot_glow]
"case" = {{ type = "solid", color = "#003366", brightness = 20 }}

[lighting.scene.ready]
on = "ready"
"case" = {{ type = "solid", color = "#00cc66", brightness = 50 }}
"##,
            wled.addr
        ),
    )
    .unwrap();

    let socket = dir.path().join("orrery.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut reader = BufReader::new(reader);
                let mut buf = Vec::new();
                while reader.read_until(0x03, &mut buf).await.unwrap_or(0) > 0 {
                    buf.pop();
                    let msg: Value = serde_json::from_slice(&buf).unwrap();
                    buf.clear();
                    let id = msg["id"].clone();
                    let result = match msg["method"].as_str().unwrap_or("") {
                        "server.info" => json!({"klippy_state": "ready"}),
                        "printer.objects.subscribe" => {
                            json!({"status": {"idle_timeout": {"state": "Ready"}}})
                        }
                        _ => json!({}),
                    };
                    let mut resp = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string().into_bytes();
                    resp.push(0x03);
                    if writer.write_all(&resp).await.is_err() {
                        return;
                    }
                }
            });
        }
    });

    // First run: saves preset 1 with tag and sets bootps = 1, then deploys `ready`.
    let mut child1 = tokio::process::Command::new(env!("CARGO_BIN_EXE_orrery-lighting"))
        .arg("--config")
        .arg(&config_path)
        .arg(&socket)
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let saved = wled.next_state().await;
    assert_eq!(saved["psave"], 1);
    assert!(saved["n"].as_str().unwrap().starts_with("orrery:"));
    let cfg_update = wled.next_cfg().await;
    assert_eq!(cfg_update["def"]["ps"], 1);
    let live1 = wled.next_state().await;
    assert!(live1.get("psave").is_none());
    assert_eq!(live1["seg"][0]["n"], "ready:case");
    let _ = child1.kill().await;

    // Second run against same MockWled: hash matches and bootps == 1 -> no psave and no /json/cfg.
    let _child2 = tokio::process::Command::new(env!("CARGO_BIN_EXE_orrery-lighting"))
        .arg("--config")
        .arg(&config_path)
        .arg(&socket)
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let live2 = wled.next_state().await;
    assert!(live2.get("psave").is_none());
    assert_eq!(live2["seg"][0]["n"], "ready:case");
    assert!(wled.cfgs_rx.try_recv().is_err());
}

#[tokio::test]
async fn klipper_backend_homing_and_display_activity_scenes() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("leds.toml");
    std::fs::write(
        &config_path,
        r##"
[lighting.controller.lcd]
backend = "klipper"
device = "neopixel LCD"
segments = { screen = [0, 2], dial = [2, 3] }

[lighting.scene.display_sleep]
on = "standby"
"lcd.screen" = { type = "solid", color = "#ffffff", brightness = 0 }
"lcd.dial" = { type = "solid", color = "#002244", brightness = 20 }

[lighting.scene.display_on]
on = "display_activity"
duration = 0.6
next = "display_sleep"
"lcd.screen" = { type = "solid", color = "#ffffff", brightness = 80 }
"lcd.dial" = { type = "solid", color = "#0088ff", brightness = 80 }

[lighting.scene.homing]
on = "homing"
"lcd.dial" = { type = "solid", color = "#ffaa00", brightness = 100 }
"##,
    )
    .unwrap();

    let socket = dir.path().join("orrery.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (led_tx, mut led_rx) = mpsc::unbounded_channel::<Value>();
    let (notify_tx, mut notify_rx) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else { return };
        let (reader, writer) = stream.into_split();
        let writer = Arc::new(tokio::sync::Mutex::new(writer));
        let w_notify = writer.clone();
        tokio::spawn(async move {
            while let Some(note) = notify_rx.recv().await {
                let mut bytes = note.to_string().into_bytes();
                bytes.push(0x03);
                if w_notify.lock().await.write_all(&bytes).await.is_err() {
                    break;
                }
            }
        });
        let mut reader = BufReader::new(reader);
        let mut buf = Vec::new();
        while reader.read_until(0x03, &mut buf).await.unwrap_or(0) > 0 {
            buf.pop();
            let msg: Value = serde_json::from_slice(&buf).unwrap();
            buf.clear();
            let id = msg["id"].clone();
            let result = match msg["method"].as_str().unwrap_or("") {
                "server.info" => json!({"klippy_state": "ready"}),
                "printer.objects.subscribe" => {
                    json!({"status": {"idle_timeout": {"state": "Idle"}, "orrery": {"homing": false, "display_activity": 5.0}}})
                }
                "printer.orrery.led_info" => json!({"led": "neopixel LCD", "count": 3}),
                "printer.orrery.set_led" => {
                    let _ = led_tx.send(msg["params"].clone());
                    json!({"ok": true})
                }
                _ => json!({}),
            };
            let mut resp = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string().into_bytes();
            resp.push(0x03);
            if writer.lock().await.write_all(&resp).await.is_err() {
                return;
            }
        }
    });

    let _child = tokio::process::Command::new(env!("CARGO_BIN_EXE_orrery-lighting"))
        .arg("--config")
        .arg(&config_path)
        .arg(&socket)
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    // 1. Initial standby -> display_sleep (dial dim at index 0, screen off at index 1).
    let init = tokio::time::timeout(Duration::from_secs(5), led_rx.recv()).await.unwrap().unwrap();
    assert_eq!(init["updates"][1]["color"], json!([0.0, 0.0, 0.0, 0.0]));

    // 2. display_activity edge -> display_on (screen 80% at index 1).
    notify_tx
        .send(json!({"jsonrpc": "2.0", "method": "notify_status_update", "params": [{"orrery": {"display_activity": 10.0}}, 1.0]}))
        .unwrap();
    let awake = tokio::time::timeout(Duration::from_secs(5), led_rx.recv()).await.unwrap().unwrap();
    assert_eq!(awake["updates"][1]["color"], json!([0.8, 0.8, 0.8, 0.0]));

    // 3. Timer expires (0.6s) -> back to display_sleep.
    let asleep = tokio::time::timeout(Duration::from_secs(5), led_rx.recv()).await.unwrap().unwrap();
    assert_eq!(asleep["updates"][1]["color"], json!([0.0, 0.0, 0.0, 0.0]));

    // 4. Homing -> updates dial to amber while screen stays off.
    notify_tx
        .send(
            json!({"jsonrpc": "2.0", "method": "notify_status_update", "params": [{"orrery": {"homing": true}}, 2.0]}),
        )
        .unwrap();
    let homing = tokio::time::timeout(Duration::from_secs(5), led_rx.recv()).await.unwrap().unwrap();
    assert_eq!(homing["updates"][0]["start"], 2);
    assert_eq!(homing["updates"][0]["color"][0], 1.0);
}

#[tokio::test]
async fn unreachable_controller_does_not_raise_ui_warning() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let unused_addr = format!("127.0.0.1:{}", listener.local_addr().unwrap().port());
    drop(listener);

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("moonraker.sock");
    let config_path = dir.path().join("leds.toml");
    std::fs::write(
        &config_path,
        format!(
            r##"
[lighting.controller.funpanel]
host = "{unused_addr}"

[lighting.scene.always]
on = ["ready", "disconnected"]
"funpanel" = {{ type = "thermometer", heater = "nonexistent_heater" }}
"##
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
                "printer.objects.subscribe" => json!({
                    "status": {
                        "idle_timeout": {"state": "Ready"}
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

    let deadline = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for unknown-heater warning"),
            Some(list) = warnings_rx.recv() => {
                assert!(
                    list.iter().all(|w| !w.contains("funpanel")),
                    "unexpected UI warning for unreachable controller: {list:?}"
                );
                if list.iter().any(|w| w.contains("nonexistent_heater")) {
                    break;
                }
            }
        }
    }

    // Give the unreachable controller loop a moment to settle and confirm no UI warning arrives.
    let quiet = tokio::time::sleep(Duration::from_millis(300));
    tokio::pin!(quiet);
    loop {
        tokio::select! {
            _ = &mut quiet => break,
            Some(list) = warnings_rx.recv() => {
                assert!(
                    list.iter().all(|w| !w.contains("funpanel")),
                    "unexpected UI warning for unreachable controller: {list:?}"
                );
            }
        }
    }

    assert!(child.try_wait().unwrap().is_none());
}
