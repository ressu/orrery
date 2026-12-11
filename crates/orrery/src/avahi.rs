//! mDNS service publishing via Avahi over D-Bus (`[avahi]` in `orrery.toml`, `[zeroconf]` in
//! `moonraker.conf`). See `docs/design/2026-11-30-zeroconf.md`.
//!
//! Announces `_moonraker._tcp` on the local network without polling or C dependencies. UPnP/SSDP
//! is omitted by design (`differences.md`).

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use orrery_dbus::{Bus, Call, Value};
use tokio::sync::{Mutex, Notify, broadcast::error::RecvError, watch};

use crate::config::Config;
use crate::server::{App, Paths};

const AVAHI_DEST: &str = "org.freedesktop.Avahi";
const AVAHI_SERVER_PATH: &str = "/";
const AVAHI_SERVER_IFACE: &str = "org.freedesktop.Avahi.Server";
const AVAHI_GROUP_IFACE: &str = "org.freedesktop.Avahi.EntryGroup";

const AVAHI_IF_UNSPEC: i32 = -1;
const AVAHI_PROTO_INET: i32 = 0;
const AVAHI_PROTO_INET6: i32 = 1;
const AVAHI_PROTO_UNSPEC: i32 = -1;

const AVAHI_SERVER_RUNNING: i32 = 2;
const AVAHI_ENTRY_GROUP_COLLISION: i32 = 3;
const AVAHI_ENTRY_GROUP_FAILURE: i32 = 4;

const SERVICE_TYPE: &str = "_moonraker._tcp";
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Configuration and runtime state for Avahi mDNS publishing.
pub struct Avahi {
    pub mdns_hostname: Option<String>,
    pub port: u16,
    pub protocol: i32,
    pub instance_uuid: String,
    done: Mutex<Option<Arc<Notify>>>,
}

impl Avahi {
    /// Parses `[avahi]` (in `orrery.toml`) and `[zeroconf]` (in `moonraker.conf`).
    /// Returns `None` when neither is enabled, plus any startup warnings.
    pub fn new(config: &Config, paths: &Paths) -> Result<(Option<Self>, Vec<String>)> {
        let avahi_table = config.section_json("avahi");
        let zeroconf_table = config.section_json("zeroconf");
        if avahi_table.is_none() && zeroconf_table.is_none() {
            return Ok((None, Vec::new()));
        }

        let mut warnings = Vec::new();
        let enabled = match avahi_table.as_ref().and_then(|t| t.get("enabled")) {
            Some(serde_json::Value::Bool(on)) => *on,
            Some(other) => anyhow::bail!("[avahi] enabled: {other} isn't true or false"),
            None => true,
        };

        // Read Moonraker's `[zeroconf]` options when present so `server.config` reports them.
        let zc_hostname = if zeroconf_table.is_some() {
            let zc = config.section("zeroconf");
            let name = zc.get_str("mdns_hostname", "");
            let enable_ssdp = zc.get_bool("enable_ssdp", false)?;
            if enable_ssdp && enabled {
                warnings.push("[zeroconf] enable_ssdp: Orrery doesn't support SSDP, so it's ignored.".to_owned());
            }
            (!name.is_empty()).then_some(name)
        } else {
            None
        };

        if !enabled {
            return Ok((None, warnings));
        }

        let avahi_hostname = match avahi_table.as_ref().and_then(|t| t.get("mdns_hostname")) {
            Some(serde_json::Value::String(s)) => {
                let s = s.trim();
                (!s.is_empty()).then(|| s.to_owned())
            }
            Some(other) => anyhow::bail!("[avahi] mdns_hostname: {other} isn't a string"),
            None => None,
        };
        let mdns_hostname = avahi_hostname.or(zc_hostname);

        let server = config.section("server");
        let host = server.get_str("host", "0.0.0.0");
        let port = u16::try_from(server.get_int("port", 7125)?)
            .map_err(|_| anyhow::anyhow!("[server] port must be between 0 and 65535"))?;
        drop(server);

        let instance_uuid = crate::webcam::instance_uuid(paths)?.simple().to_string();
        Ok((
            Some(Self {
                mdns_hostname,
                port,
                protocol: protocol_for_host(&host),
                instance_uuid,
                done: Mutex::new(None),
            }),
            warnings,
        ))
    }
}

fn protocol_for_host(host: &str) -> i32 {
    if host == "0.0.0.0" {
        return AVAHI_PROTO_INET;
    }
    if host == "::" || host.eq_ignore_ascii_case("all") {
        return AVAHI_PROTO_UNSPEC;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(_)) => AVAHI_PROTO_INET,
        Ok(IpAddr::V6(_)) => AVAHI_PROTO_INET6,
        Err(_) => AVAHI_PROTO_UNSPEC,
    }
}

pub fn start(app: &Arc<App>) {
    let Some(avahi) = &app.avahi else { return };
    let done = Arc::new(Notify::new());
    *avahi.done.try_lock().expect("avahi done lock") = Some(done.clone());
    let app = app.clone();
    tokio::spawn(async move {
        run(app).await;
        done.notify_waiters();
    });
}

/// Waits briefly for the Avahi task to free its entry group on shutdown.
pub async fn on_exit(app: &App) {
    let Some(avahi) = &app.avahi else { return };
    let done = avahi.done.lock().await.clone();
    if let Some(done) = done {
        let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, done.notified()).await;
    }
}

async fn run(app: Arc<App>) {
    let Some(avahi) = &app.avahi else { return };
    let bus = match Bus::system().await {
        Ok(bus) => bus,
        Err(e) => {
            app.add_warning(format!("Orrery can't connect to the system D-Bus, so Avahi mDNS discovery is off: {e}"));
            return;
        }
    };
    let shutdown = app.shutdown.subscribe();
    if let Err(e) = publish_on(&bus, avahi, shutdown).await {
        app.add_warning(format!("Avahi isn't available on the system bus, so mDNS discovery is off: {e}"));
    }
}

async fn publish_on(bus: &Bus, avahi: &Avahi, mut shutdown: watch::Receiver<bool>) -> orrery_dbus::Result<()> {
    let server_rule =
        format!("type='signal',sender='{AVAHI_DEST}',interface='{AVAHI_SERVER_IFACE}',member='StateChanged'");
    let group_rule =
        format!("type='signal',sender='{AVAHI_DEST}',interface='{AVAHI_GROUP_IFACE}',member='StateChanged'");
    let mut signals = bus.subscribe(&server_rule).await?;
    let _ = bus.subscribe(&group_rule).await?;

    let state = server_state(bus).await?;
    let mut group_path: Option<String> = None;
    let mut current_name = initial_service_name(bus, avahi.mdns_hostname.as_deref()).await;

    if state == AVAHI_SERVER_RUNNING {
        let path = create_and_commit(bus, avahi, &current_name).await?;
        tracing::info!("Avahi mDNS publishing \"{current_name}\" ({SERVICE_TYPE}) on port {}", avahi.port);
        group_path = Some(path);
    }

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    if let Some(path) = group_path.as_deref() {
                        let _ = free_group(bus, path).await;
                    }
                    break;
                }
            }
            msg = signals.recv() => {
                match msg {
                    Ok(msg) => {
                        let Some(iface) = msg.interface.as_deref() else { continue };
                        let Some(member) = msg.member.as_deref() else { continue };
                        if member != "StateChanged" {
                            continue;
                        }
                        if iface == AVAHI_SERVER_IFACE {
                            let Some(new_state) = msg.body.first().and_then(Value::as_i32) else { continue };
                            if new_state == AVAHI_SERVER_RUNNING {
                                if let Some(old) = group_path.take() {
                                    let _ = free_group(bus, &old).await;
                                }
                                current_name = initial_service_name(bus, avahi.mdns_hostname.as_deref()).await;
                                match create_and_commit(bus, avahi, &current_name).await {
                                    Ok(path) => {
                                        tracing::info!("Avahi mDNS publishing \"{current_name}\" ({SERVICE_TYPE}) on port {}", avahi.port);
                                        group_path = Some(path);
                                    }
                                    Err(e) => tracing::warn!("Avahi mDNS failed to publish after server restart: {e}"),
                                }
                            }
                        } else if iface == AVAHI_GROUP_IFACE && msg.path.as_deref() == group_path.as_deref() {
                            let Some(new_state) = msg.body.first().and_then(Value::as_i32) else { continue };
                            if new_state == AVAHI_ENTRY_GROUP_COLLISION {
                                if let Some(path) = group_path.as_deref() {
                                    match alt_service_name(bus, &current_name).await {
                                        Ok(alt) => {
                                            current_name = alt;
                                            if let Err(e) = reset_and_commit(bus, path, avahi, &current_name).await {
                                                tracing::warn!("Avahi mDNS failed to republish after collision: {e}");
                                            } else {
                                                tracing::info!("Avahi mDNS name collision; using \"{current_name}\"");
                                            }
                                        }
                                        Err(e) => tracing::warn!("Avahi mDNS collision and GetAlternativeServiceName failed: {e}"),
                                    }
                                }
                            } else if new_state == AVAHI_ENTRY_GROUP_FAILURE {
                                let err = msg.body.get(1).and_then(Value::as_str).unwrap_or("unknown error");
                                tracing::warn!("Avahi entry group failed: {err}");
                            }
                        }
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
        }
    }
    Ok(())
}

async fn server_state(bus: &Bus) -> orrery_dbus::Result<i32> {
    let reply = bus
        .call(Call {
            destination: AVAHI_DEST,
            path: AVAHI_SERVER_PATH,
            interface: AVAHI_SERVER_IFACE,
            member: "GetState",
            args: vec![],
        })
        .await?;
    Ok(reply.first().and_then(Value::as_i32).unwrap_or(0))
}

async fn server_hostname(bus: &Bus) -> Option<String> {
    let reply = bus
        .call(Call {
            destination: AVAHI_DEST,
            path: AVAHI_SERVER_PATH,
            interface: AVAHI_SERVER_IFACE,
            member: "GetHostName",
            args: vec![],
        })
        .await
        .ok()?;
    reply.first().and_then(Value::as_str).map(str::to_owned)
}

async fn initial_service_name(bus: &Bus, configured: Option<&str>) -> String {
    let host = match configured {
        Some(name) => strip_local_suffix(name).to_owned(),
        None => server_hostname(bus).await.unwrap_or_else(os_hostname),
    };
    format!("Orrery @ {host}")
}

fn strip_local_suffix(name: &str) -> &str {
    let trimmed = name.trim_end_matches('.');
    trimmed.strip_suffix(".local").unwrap_or(trimmed)
}

fn os_hostname() -> String {
    rustix::system::uname().nodename().to_string_lossy().into_owned()
}

async fn alt_service_name(bus: &Bus, name: &str) -> orrery_dbus::Result<String> {
    let reply = bus
        .call(Call {
            destination: AVAHI_DEST,
            path: AVAHI_SERVER_PATH,
            interface: AVAHI_SERVER_IFACE,
            member: "GetAlternativeServiceName",
            args: vec![Value::str(name)],
        })
        .await?;
    Ok(reply.first().and_then(Value::as_str).unwrap_or(name).to_owned())
}

async fn create_and_commit(bus: &Bus, avahi: &Avahi, service_name: &str) -> orrery_dbus::Result<String> {
    let reply = bus
        .call(Call {
            destination: AVAHI_DEST,
            path: AVAHI_SERVER_PATH,
            interface: AVAHI_SERVER_IFACE,
            member: "EntryGroupNew",
            args: vec![],
        })
        .await?;
    let path = reply
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| orrery_dbus::Error::Connect("Avahi EntryGroupNew returned no path".into()))?
        .to_owned();
    add_and_commit(bus, &path, avahi, service_name).await?;
    Ok(path)
}

async fn reset_and_commit(bus: &Bus, path: &str, avahi: &Avahi, service_name: &str) -> orrery_dbus::Result<()> {
    bus.call(Call { destination: AVAHI_DEST, path, interface: AVAHI_GROUP_IFACE, member: "Reset", args: vec![] })
        .await?;
    add_and_commit(bus, path, avahi, service_name).await
}

async fn add_and_commit(bus: &Bus, path: &str, avahi: &Avahi, service_name: &str) -> orrery_dbus::Result<()> {
    let txt = txt_records(&avahi.instance_uuid);
    let host_arg = match avahi.mdns_hostname.as_deref() {
        Some(configured) => {
            let short = strip_local_suffix(configured);
            let sys = server_hostname(bus).await;
            if sys.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(short)) {
                String::new()
            } else {
                format!("{short}.local")
            }
        }
        None => String::new(),
    };

    let res = bus
        .call(Call {
            destination: AVAHI_DEST,
            path,
            interface: AVAHI_GROUP_IFACE,
            member: "AddService",
            args: vec![
                Value::I32(AVAHI_IF_UNSPEC),
                Value::I32(avahi.protocol),
                Value::U32(0),
                Value::str(service_name),
                Value::str(SERVICE_TYPE),
                Value::str(""),
                Value::str(&host_arg),
                Value::U16(avahi.port),
                txt.clone(),
            ],
        })
        .await;

    if let Err(e) = res {
        if !host_arg.is_empty() {
            tracing::warn!(
                "Avahi AddService with host {host_arg} failed ({e}); falling back to Avahi's default host name"
            );
            bus.call(Call {
                destination: AVAHI_DEST,
                path,
                interface: AVAHI_GROUP_IFACE,
                member: "AddService",
                args: vec![
                    Value::I32(AVAHI_IF_UNSPEC),
                    Value::I32(avahi.protocol),
                    Value::U32(0),
                    Value::str(service_name),
                    Value::str(SERVICE_TYPE),
                    Value::str(""),
                    Value::str(""),
                    Value::U16(avahi.port),
                    txt,
                ],
            })
            .await?;
        } else {
            return Err(e);
        }
    }

    bus.call(Call { destination: AVAHI_DEST, path, interface: AVAHI_GROUP_IFACE, member: "Commit", args: vec![] })
        .await?;
    Ok(())
}

async fn free_group(bus: &Bus, path: &str) -> orrery_dbus::Result<()> {
    bus.call(Call { destination: AVAHI_DEST, path, interface: AVAHI_GROUP_IFACE, member: "Free", args: vec![] })
        .await?;
    Ok(())
}

fn txt_records(instance_uuid: &str) -> Value {
    let entries = [format!("uuid={instance_uuid}"), format!("version={}", orrery_build::VERSION)];
    let items = entries
        .into_iter()
        .map(|s| Value::Array("y".into(), s.into_bytes().into_iter().map(Value::Byte).collect()))
        .collect();
    Value::Array("ay".into(), items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use orrery_dbus::{Kind, Message};
    use std::path::PathBuf;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    fn test_paths(dir: &std::path::Path) -> Paths {
        Paths { data: dir.to_path_buf(), config_file: dir.join("moonraker.conf"), log_file: None, database: None }
    }

    #[test]
    fn config_none_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::parse("[server]\nport: 7125\n").unwrap();
        let (avahi, warnings) = Avahi::new(&config, &test_paths(dir.path())).unwrap();
        assert!(avahi.is_none());
        assert!(warnings.is_empty());
    }

    #[test]
    fn config_zeroconf_with_ssdp_warns() {
        let dir = tempfile::tempdir().unwrap();
        let config =
            Config::parse("[server]\nport: 7126\n[zeroconf]\nmdns_hostname: bluev2\nenable_ssdp: True\n").unwrap();
        let (avahi, warnings) = Avahi::new(&config, &test_paths(dir.path())).unwrap();
        let avahi = avahi.expect("avahi enabled");
        assert_eq!(avahi.mdns_hostname.as_deref(), Some("bluev2"));
        assert_eq!(avahi.port, 7126);
        assert_eq!(avahi.protocol, AVAHI_PROTO_INET);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("SSDP"));
    }

    #[test]
    fn config_avahi_overrides_zeroconf() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::parse("[zeroconf]\nmdns_hostname: old\n").unwrap();
        let toml_path = PathBuf::from("orrery.toml");
        config.parse_toml("[avahi]\nenabled = false\n", &toml_path).unwrap();
        let (avahi, warnings) = Avahi::new(&config, &test_paths(dir.path())).unwrap();
        assert!(avahi.is_none());
        assert!(warnings.is_empty());

        let mut config = Config::parse("[zeroconf]\nmdns_hostname: old\n").unwrap();
        config.parse_toml("[avahi]\nmdns_hostname = \"new\"\n", &toml_path).unwrap();
        let (avahi, _) = Avahi::new(&config, &test_paths(dir.path())).unwrap();
        assert_eq!(avahi.unwrap().mdns_hostname.as_deref(), Some("new"));
    }

    #[test]
    fn protocol_selection() {
        assert_eq!(protocol_for_host("0.0.0.0"), AVAHI_PROTO_INET);
        assert_eq!(protocol_for_host("192.168.1.5"), AVAHI_PROTO_INET);
        assert_eq!(protocol_for_host("::"), AVAHI_PROTO_UNSPEC);
        assert_eq!(protocol_for_host("::1"), AVAHI_PROTO_INET6);
        assert_eq!(protocol_for_host("all"), AVAHI_PROTO_UNSPEC);
    }

    #[test]
    fn txt_records_have_expected_keys() {
        let Value::Array(sig, items) = txt_records("abc123") else {
            panic!("expected array");
        };
        assert_eq!(sig, "ay");
        let strings: Vec<String> = items
            .into_iter()
            .map(|item| {
                let Value::Array(_, bytes) = item else { panic!("expected byte array") };
                let raw: Vec<u8> = bytes
                    .into_iter()
                    .map(|b| match b {
                        Value::Byte(v) => v,
                        _ => panic!("expected byte"),
                    })
                    .collect();
                String::from_utf8(raw).unwrap()
            })
            .collect();
        assert_eq!(strings, vec![format!("uuid=abc123"), format!("version={}", orrery_build::VERSION)]);
    }

    #[tokio::test]
    async fn publishes_handles_collision_and_frees_on_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("avahi.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);

            let mut auth_line = String::new();
            reader.read_line(&mut auth_line).await.unwrap();
            assert!(auth_line.starts_with('\0') && auth_line.contains("AUTH EXTERNAL"));
            write_half.write_all(b"OK 1234\r\n").await.unwrap();
            let mut begin = String::new();
            reader.read_line(&mut begin).await.unwrap();
            assert_eq!(begin, "BEGIN\r\n");

            let mut serial = 1u32;
            let mut committed_once = false;
            loop {
                let mut head = [0u8; 16];
                if reader.read_exact(&mut head).await.is_err() {
                    break;
                }
                let total = Message::length(&head).unwrap();
                let mut buf = vec![0u8; total];
                buf[..16].copy_from_slice(&head);
                reader.read_exact(&mut buf[16..]).await.unwrap();
                let msg = Message::decode(&buf).unwrap();
                let member = msg.member.as_deref().unwrap_or_default();
                let mut reply = Message::new(Kind::Return);
                reply.reply_serial = Some(msg.serial);
                reply.serial = serial;
                serial += 1;

                match member {
                    "Hello" => reply.body = vec![Value::str(":1.1")],
                    "AddMatch" => {}
                    "GetState" => reply.body = vec![Value::I32(AVAHI_SERVER_RUNNING)],
                    "GetHostName" => reply.body = vec![Value::str("printer")],
                    "EntryGroupNew" => reply.body = vec![Value::path("/Client0/EntryGroup1")],
                    "AddService" => {
                        let name = msg.body[3].as_str().unwrap().to_owned();
                        let stype = msg.body[4].as_str().unwrap().to_owned();
                        let port = match msg.body[7] {
                            Value::U16(p) => p,
                            _ => 0,
                        };
                        events_tx.send(format!("AddService:{name}:{stype}:{port}")).unwrap();
                    }
                    "Commit" => {
                        events_tx.send("Commit".to_owned()).unwrap();
                        write_half.write_all(&reply.encode()).await.unwrap();
                        if !committed_once {
                            committed_once = true;
                            let mut sig = Message::new(Kind::Signal);
                            sig.serial = serial;
                            serial += 1;
                            sig.sender = Some(AVAHI_DEST.into());
                            sig.path = Some("/Client0/EntryGroup1".into());
                            sig.interface = Some(AVAHI_GROUP_IFACE.into());
                            sig.member = Some("StateChanged".into());
                            sig.body = vec![Value::I32(AVAHI_ENTRY_GROUP_COLLISION), Value::str("collision")];
                            write_half.write_all(&sig.encode()).await.unwrap();
                        }
                        continue;
                    }
                    "GetAlternativeServiceName" => {
                        let name = msg.body[0].as_str().unwrap();
                        reply.body = vec![Value::str(&format!("{name} #2"))];
                    }
                    "Reset" => {
                        events_tx.send("Reset".to_owned()).unwrap();
                    }
                    "Free" => {
                        events_tx.send("Free".to_owned()).unwrap();
                        write_half.write_all(&reply.encode()).await.unwrap();
                        break;
                    }
                    other => panic!("unexpected D-Bus call: {other}"),
                }
                write_half.write_all(&reply.encode()).await.unwrap();
            }
        });

        let bus = Bus::connect(&sock_path).await.unwrap();
        let avahi = Avahi {
            mdns_hostname: None,
            port: 7125,
            protocol: AVAHI_PROTO_INET,
            instance_uuid: "test-uuid".into(),
            done: Mutex::new(None),
        };
        let (tx, rx) = watch::channel(false);
        let pub_task = tokio::spawn(async move { publish_on(&bus, &avahi, rx).await });

        let mut seen = Vec::new();
        for _ in 0..5 {
            seen.push(events_rx.recv().await.unwrap());
        }
        assert_eq!(
            seen,
            vec![
                "AddService:Orrery @ printer:_moonraker._tcp:7125",
                "Commit",
                "Reset",
                "AddService:Orrery @ printer #2:_moonraker._tcp:7125",
                "Commit",
            ]
        );

        let _ = tx.send(true);
        assert_eq!(events_rx.recv().await.unwrap(), "Free");
        pub_task.await.unwrap().unwrap();
        server_task.await.unwrap();
    }
}
