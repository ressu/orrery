//! The connection to Klippy's API socket, after Moonraker's `klippy_connection.py` and
//! `klippy_apis.py`.
//!
//! - Connects and reconnects, then runs Moonraker's startup sequence: `info` until Klippy leaves
//!   `startup`, subscribe to `webhooks` and gcode output, register Klippy's endpoints as
//!   `printer.*` methods, and check the required printer objects.
//! - Keeps one Klippy subscription that is the union of every client's, and sends each client
//!   only the fields it asked for.
//! - Serves the `printer.print.*` and restart endpoints that Moonraker builds on gcode.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};

use crate::api::{ApiError, ApiResult, ConnId, Request, RequestType, Transport, Transports, handler};
use crate::server::{App, Event};
use orrery_proto::klippy as wire;

const INIT_TIME: Duration = Duration::from_millis(250);
/// Endpoints Moonraker uses itself and doesn't offer to clients.
const RESERVED_ENDPOINTS: &[&str] = &["list_endpoints", "gcode/subscribe_output", "register_remote_method"];
/// Printer objects Moonraker needs for full function.
const REQUIRED_OBJECTS: &[&str] = &["virtual_sdcard", "display_status", "pause_resume"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KlippyState {
    Disconnected,
    Startup,
    Ready,
    Error,
    Shutdown,
}

impl KlippyState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::Startup => "startup",
            Self::Ready => "ready",
            Self::Error => "error",
            Self::Shutdown => "shutdown",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "ready" => Self::Ready,
            "error" => Self::Error,
            "shutdown" => Self::Shutdown,
            _ => Self::Startup,
        }
    }
}

/// Who a subscription belongs to: a websocket client, or orrery itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Subscriber {
    Conn(ConnId),
    Host,
}

type Pending = HashMap<u64, oneshot::Sender<Result<Value, ApiError>>>;

struct Inner {
    writer: Option<mpsc::UnboundedSender<Vec<u8>>>,
    pending: Pending,
    next_id: u64,
    state: KlippyState,
    state_message: String,
    initializing: bool,
    missing_reqs: Vec<String>,
    /// Requested `{object: [fields] | null}` per subscriber.
    subscriptions: HashMap<Subscriber, Map<String, Value>>,
    /// Latest known fields of every subscribed object.
    cache: Map<String, Value>,
    /// The `[virtual_sdcard] path` from Klipper's config, once known.
    sdcard_path: Option<String>,
    /// The `log_file` from Klippy's `info`, once known.
    log_file: Option<String>,
    /// Klippy's process, from the socket's peer.
    pid: Option<u32>,
}

pub struct Klippy {
    socket: PathBuf,
    inner: Mutex<Inner>,
    /// Serializes subscription changes, as Moonraker's `subscription_lock` does.
    subscription_lock: tokio::sync::Mutex<()>,
}

impl Klippy {
    pub fn new(socket: PathBuf) -> Self {
        Self {
            socket,
            inner: Mutex::new(Inner {
                writer: None,
                pending: HashMap::new(),
                next_id: 1,
                state: KlippyState::Disconnected,
                state_message: "Klippy Disconnected".into(),
                initializing: false,
                missing_reqs: Vec::new(),
                subscriptions: HashMap::new(),
                cache: Map::new(),
                sdcard_path: None,
                log_file: None,
                pid: None,
            }),
            subscription_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("klippy lock")
    }

    /// True while orrery sets up a new Klippy connection, before it reports ready.
    pub fn is_initializing(&self) -> bool {
        self.lock().initializing
    }

    pub fn state(&self) -> (KlippyState, String) {
        let i = self.lock();
        (i.state, i.state_message.clone())
    }

    #[cfg(test)]
    pub(crate) fn set_state_for_test(&self, state: KlippyState) {
        self.lock().state = state;
    }

    pub fn is_connected(&self) -> bool {
        self.lock().writer.is_some()
    }

    /// Waits up to 20 seconds for a connected Klippy to finish starting, as Moonraker's
    /// `wait_started`. Returns whether Klippy is connected.
    pub async fn wait_started(&self) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while self.is_connected() && self.lock().initializing && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.is_connected()
    }

    /// Klipper's log file, as Klippy reported it. Moonraker falls back to `/tmp/klippy.log`.
    pub fn log_file(&self) -> PathBuf {
        PathBuf::from(self.lock().log_file.clone().unwrap_or_else(|| "/tmp/klippy.log".into()))
    }

    /// Klipper's log file, only when Klippy has reported it.
    pub fn reported_log_file(&self) -> Option<PathBuf> {
        self.lock().log_file.clone().map(PathBuf::from)
    }

    pub fn missing_requirements(&self) -> Vec<String> {
        self.lock().missing_reqs.clone()
    }

    /// Klippy's process id, while connected.
    pub fn pid(&self) -> Option<u32> {
        self.lock().pid
    }

    /// A copy of the subscription cache for one object.
    pub fn cached(&self, object: &str) -> Option<Value> {
        self.lock().cache.get(object).cloned()
    }

    pub fn remove_subscription(&self, sub: Subscriber) {
        self.lock().subscriptions.remove(&sub);
    }

    /// Sends a request to Klippy. An empty result becomes `"ok"`, as in Moonraker.
    pub async fn request(&self, method: &str, params: Value, timeout: Option<Duration>) -> ApiResult {
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut i = self.lock();
            let Some(writer) = i.writer.clone() else {
                return Err(ApiError::new(503, "Klippy Host not connected"));
            };
            let id = i.next_id;
            i.next_id += 1;
            i.pending.insert(id, tx);
            let msg = json!({"id": id, "method": method, "params": params});
            if writer.send(wire::encode(&msg)).is_err() {
                i.pending.remove(&id);
                return Err(ApiError::new(503, "Klippy Disconnected"));
            }
            id
        };
        let outcome = match timeout {
            Some(t) => match tokio::time::timeout(t, rx).await {
                Ok(r) => r,
                Err(_) => {
                    self.lock().pending.remove(&id);
                    return Err(ApiError::new(500, format!("Klippy request {method} timed out")));
                }
            },
            None => rx.await,
        };
        outcome.unwrap_or_else(|_| Err(ApiError::new(503, "Klippy Disconnected")))
    }

    /// Subscribes `sub` to `objects`, replacing its previous subscription. Klippy gets the union
    /// of all subscriptions; the reply holds only what `sub` asked for.
    pub async fn subscribe(&self, app: &App, sub: Subscriber, objects: Map<String, Value>) -> ApiResult {
        self.subscribe_inner(app, sub, objects, false).await
    }

    /// Adds objects to orrery's own subscription, as `klippy_apis.subscribe_objects` does.
    pub async fn subscribe_host(&self, app: &App, objects: Map<String, Value>) -> ApiResult {
        self.subscribe_inner(app, Subscriber::Host, objects, true).await
    }

    /// With `merge`, `objects` is added to the subscriber's existing objects instead of replacing
    /// them. The merge happens under the lock, so two components subscribing at once both keep
    /// their objects.
    async fn subscribe_inner(&self, app: &App, sub: Subscriber, objects: Map<String, Value>, merge: bool) -> ApiResult {
        let _guard = self.subscription_lock.lock().await;
        let mut objects = objects;
        let union = {
            let i = self.lock();
            if merge && let Some(prev) = i.subscriptions.get(&sub) {
                let mut merged = prev.clone();
                merged.extend(objects);
                objects = merged;
            }
            let mut all = objects.clone();
            for (k, s) in &i.subscriptions {
                if *k == sub {
                    continue;
                }
                for (obj, fields) in s {
                    let merged = match (all.get(obj), fields) {
                        (None, f) => f.clone(),
                        (Some(Value::Null), _) | (Some(_), Value::Null) => Value::Null,
                        (Some(Value::Array(a)), Value::Array(b)) => {
                            let mut u = a.clone();
                            u.extend(b.iter().filter(|x| !a.contains(x)).cloned());
                            Value::Array(u)
                        }
                        (Some(a), _) => a.clone(),
                    };
                    all.insert(obj.clone(), merged);
                }
            }
            all
        };
        let params = json!({"objects": union, "response_template": {"method": "process_status_update"}});
        let mut result = self.request("objects/subscribe", params, Some(Duration::from_secs(20))).await?;
        let eventtime = result["eventtime"].as_f64().unwrap_or_default();
        let all_status = result.get("status").and_then(Value::as_object).cloned().unwrap_or_default();

        let mut pruned = Map::new();
        let mut diff = Map::new();
        {
            let mut i = self.lock();
            // Remove `sub` before `process_status_update` so it doesn't receive `diff` twice;
            // it's re-inserted below once `diff` is sent.
            i.subscriptions.remove(&sub);
            for (obj, fields) in &all_status {
                let fields = fields.as_object().cloned().unwrap_or_default();
                if let Some(Value::Object(cached)) = i.cache.get(obj) {
                    let changed: Map<String, Value> = fields
                        .iter()
                        .filter(|(k, v)| cached.get(*k).is_some_and(|c| c != *v))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    if !changed.is_empty() {
                        diff.insert(obj.clone(), Value::Object(changed));
                    }
                }
                let mut to_cache = fields.clone();
                if obj == "configfile" {
                    // Large and never changing, so Moonraker doesn't cache them.
                    to_cache.remove("config");
                    to_cache.remove("settings");
                }
                i.cache.insert(obj.clone(), Value::Object(to_cache));
                match objects.get(obj) {
                    Some(Value::Array(wanted)) => {
                        let picked: Map<String, Value> =
                            fields.into_iter().filter(|(k, _)| wanted.iter().any(|w| w.as_str() == Some(k))).collect();
                        pruned.insert(obj.clone(), Value::Object(picked));
                    }
                    Some(_) => {
                        pruned.insert(obj.clone(), Value::Object(fields));
                    }
                    None => {}
                }
            }
            i.cache.retain(|k, _| all_status.contains_key(k));
        }
        if !diff.is_empty() {
            // The reply shows changes the other subscribers haven't seen yet.
            self.process_status_update(app, eventtime, diff);
        }
        if !objects.is_empty() {
            self.lock().subscriptions.insert(sub, objects);
        }
        result["status"] = Value::Object(pruned);
        Ok(result)
    }

    fn process_status_update(&self, app: &App, eventtime: f64, status: Map<String, Value>) {
        let mut shutdown = false;
        let deliveries: Vec<(Vec<Subscriber>, Map<String, Value>)> = {
            let mut guard = self.lock();
            let i = &mut *guard;
            if let Some(wh) = status.get("webhooks") {
                if let Some(msg) = wh.get("state_message").and_then(Value::as_str) {
                    i.state_message = msg.to_owned();
                }
                if let Some(s) = wh.get("state").and_then(Value::as_str) {
                    let new_state = KlippyState::parse(s);
                    if new_state == KlippyState::Shutdown && !i.initializing && i.state != KlippyState::Shutdown {
                        tracing::info!("Klippy has shutdown");
                        shutdown = true;
                    }
                    i.state = new_state;
                }
            }
            // Subscribers that asked for the same objects get the same update, so it's picked
            // and, for clients, written once. Frontends usually ask for the same objects.
            let mut groups: Vec<(&Map<String, Value>, Vec<Subscriber>)> = Vec::new();
            for (sub, wanted) in &i.subscriptions {
                match groups.iter_mut().find(|(w, _)| *w == wanted) {
                    Some((_, subs)) => subs.push(*sub),
                    None => groups.push((wanted, vec![*sub])),
                }
            }
            let deliveries = groups
                .into_iter()
                .map(|(wanted, subs)| (subs, pick(&status, wanted)))
                .filter(|(_, s)| !s.is_empty())
                .collect();
            // The cache takes the update itself, after the subscribers' copies are made.
            for (obj, fields) in status {
                match (i.cache.get_mut(&obj), fields) {
                    (Some(Value::Object(dst)), Value::Object(src)) => dst.extend(src),
                    (Some(_), _) => {}
                    (None, Value::Object(src)) => {
                        i.cache.insert(obj, Value::Object(src));
                    }
                    (None, _) => {
                        i.cache.insert(obj, Value::Object(Map::new()));
                    }
                }
            }
            deliveries
        };
        if shutdown {
            app.send_event(Event::KlippyShutdown);
        }
        for (subs, status) in deliveries {
            if subs.contains(&Subscriber::Host)
                && let Some(Value::Object(ps)) = status.get("print_stats")
            {
                app.send_event(Event::PrintStats(ps.clone()));
            }
            let conns: Vec<ConnId> = subs
                .iter()
                .filter_map(|s| match s {
                    Subscriber::Conn(id) => Some(*id),
                    Subscriber::Host => None,
                })
                .collect();
            if !conns.is_empty() {
                let msg = json!({"jsonrpc": "2.0", "method": "notify_status_update", "params": [status, eventtime]});
                app.notify_conns(&conns, "status_update", msg.to_string());
            }
        }
    }
}

/// The fields of `status` that a subscription asked for: `{object: [fields] | null}`.
fn pick(status: &Map<String, Value>, wanted: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (obj, fields) in status {
        let Some(want) = wanted.get(obj) else { continue };
        let Value::Object(fields) = fields else { continue };
        let picked: Map<String, Value> = match want {
            Value::Array(w) => fields
                .iter()
                .filter(|(k, _)| w.iter().any(|x| x.as_str() == Some(k.as_str())))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            _ => fields.clone(),
        };
        if !picked.is_empty() {
            out.insert(obj.clone(), Value::Object(picked));
        }
    }
    out
}

/// Connects to Klippy, initializes, and reconnects whenever the connection drops.
pub async fn run(app: Arc<App>) {
    loop {
        let stream = loop {
            match UnixStream::connect(&app.klippy.socket).await {
                Ok(s) => break s,
                Err(_) => tokio::time::sleep(INIT_TIME).await,
            }
        };
        tracing::info!("Klippy Connection Established");
        let pid = stream.peer_cred().ok().and_then(|c| c.pid()).and_then(|p| u32::try_from(p).ok());
        let found = app.clone();
        tokio::spawn(async move { found.machine.services.found_klippy(pid).await });
        let (read, mut write) = stream.into_split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        {
            let mut i = app.klippy.lock();
            i.writer = Some(tx);
            i.pid = pid;
            i.state = KlippyState::Startup;
            i.initializing = true;
        }
        let writer = tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                if write.write_all(&frame).await.is_err() {
                    break;
                }
            }
        });
        let init = tokio::spawn(initialize(app.clone()));
        read_loop(&app, read).await;
        init.abort();
        writer.abort();
        on_disconnect(&app);
    }
}

async fn read_loop(app: &Arc<App>, read: tokio::net::unix::OwnedReadHalf) {
    let mut reader = BufReader::new(read);
    loop {
        match wire::read_message(&mut reader).await {
            Ok(Some(msg)) => handle_message(app, msg),
            Ok(None) => return,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                tracing::warn!("Klippy sent a message that isn't JSON: {e}");
            }
            Err(e) => {
                tracing::info!("Klippy connection error: {e}");
                return;
            }
        }
    }
}

/// Asks Klippy to send calls to `method` (from `action_call_remote_method`) to orrery.
pub async fn register_remote_method(app: &Arc<App>, method: &str) {
    let params = json!({"response_template": {"method": method}, "remote_method": method});
    if let Err(e) = app.klippy.request("register_remote_method", params, None).await {
        tracing::warn!("Unable to register method '{method}': {e}");
    }
}

/// Klipper prints a file a reader reads from the cache, and reports the cache's name. Every
/// message from Klipper passes here first, so the rest of Orrery, and every client, sees the
/// file's own name: `print_stats.filename` and `virtual_sdcard.file_path`.
fn map_printed_names(app: &App, msg: &mut Value) {
    let status = if msg.get("method").and_then(Value::as_str) == Some("process_status_update") {
        msg.get_mut("params").and_then(|p| p.get_mut("status"))
    } else {
        msg.get_mut("result").and_then(|r| r.get_mut("status"))
    };
    let Some(Value::Object(status)) = status else { return };
    for (object, field) in [("print_stats", "filename"), ("virtual_sdcard", "file_path")] {
        let Some(value) = status.get_mut(object).and_then(|o| o.get_mut(field)) else { continue };
        if let Some(name) =
            value.as_str().and_then(|n| crate::files::processors::file_for_printed(n, &app.files.processors))
        {
            *value = Value::String(name);
        }
    }
}

fn handle_message(app: &Arc<App>, mut msg: Value) {
    map_printed_names(app, &mut msg);
    if let Some(method) = msg.get("method").and_then(Value::as_str) {
        let method = method.to_owned();
        let mut params = msg.get_mut("params").map(Value::take).unwrap_or_default();
        match method.as_str() {
            "process_status_update" => {
                let eventtime = params["eventtime"].as_f64().unwrap_or_default();
                let status = match params.get_mut("status").map(Value::take) {
                    Some(Value::Object(status)) => status,
                    _ => Map::new(),
                };
                app.klippy.process_status_update(app, eventtime, status);
            }
            "process_gcode_response" => {
                if let Some(line) = params.get("response").and_then(Value::as_str) {
                    app.send_event(Event::GcodeResponse(line.to_owned()));
                }
            }
            m if crate::actions::is_remote_method(app, m) => {
                tokio::spawn(crate::actions::from_klipper(app.clone(), m.to_owned(), params));
            }
            other => match app.extensions.method_conn(other) {
                Some(conn) => crate::extensions::forward_remote_method(app, conn, other, &params),
                None => tracing::info!("Unknown method received: {other}"),
            },
        }
        return;
    }
    let Some(id) = msg.get("id").and_then(Value::as_u64) else { return };
    let Some(tx) = app.klippy.lock().pending.remove(&id) else {
        tracing::info!("No request matching request ID: {id}");
        return;
    };
    let outcome = match msg.get("result") {
        Some(result) if is_falsy(result) => Ok(json!("ok")),
        Some(result) => Ok(result.clone()),
        None => {
            let err = match msg.get("error") {
                Some(Value::Object(e)) => {
                    e.get("message").and_then(Value::as_str).unwrap_or("Malformed Klippy Response")
                }
                Some(Value::String(s)) => s.as_str(),
                _ => "Malformed Klippy Response",
            };
            Err(ApiError::bad_request(err))
        }
    };
    let _ = tx.send(outcome);
}

/// Python truthiness, which Moonraker uses to turn empty results into `"ok"`.
fn is_falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}

fn on_disconnect(app: &Arc<App>) {
    let pending = {
        let mut i = app.klippy.lock();
        i.writer = None;
        i.pid = None;
        i.state = KlippyState::Disconnected;
        i.state_message = "Klippy Disconnected".into();
        i.initializing = false;
        i.subscriptions.clear();
        i.cache.clear();
        i.missing_reqs.clear();
        std::mem::take(&mut i.pending)
    };
    for (_, tx) in pending {
        let _ = tx.send(Err(ApiError::new(503, "Klippy Disconnected")));
    }
    tracing::info!("Klippy Connection Removed");
    app.send_event(Event::KlippyDisconnected);
}

/// Moonraker's `_init_klippy_connection` and `_check_ready`.
async fn initialize(app: Arc<App>) {
    let mut identified = false;
    loop {
        tokio::time::sleep(INIT_TIME).await;
        let params = if identified {
            json!({})
        } else {
            json!({"client_info": {"program": "orrery", "version": orrery_build::VERSION}})
        };
        let Ok(info) = app.klippy.request("info", params, None).await else { continue };
        if let Some(msg) = info.get("state_message").and_then(Value::as_str) {
            app.klippy.lock().state_message = msg.to_owned();
        }
        if let Some(log_file) = info.get("log_file").and_then(Value::as_str) {
            app.klippy.lock().log_file = Some(log_file.to_owned());
        }
        let Some(state) = info.get("state").and_then(Value::as_str) else { continue };
        if !identified {
            identified = true;
            register_klippy_endpoints(&app).await;
        }
        let state = KlippyState::parse(state);
        app.klippy.lock().state = state;
        if state == KlippyState::Startup {
            continue;
        }
        let mut webhooks = Map::new();
        webhooks.insert("webhooks".into(), Value::Null);
        if let Err(e) = app.klippy.subscribe_host(&app, webhooks).await {
            tracing::warn!("Unable to subscribe to webhooks object: {e}");
        }
        let template = json!({"response_template": {"method": "process_gcode_response"}});
        if let Err(e) = app.klippy.request("gcode/subscribe_output", template, None).await {
            tracing::warn!("Unable to register gcode output subscription: {e}");
        }
        register_klippy_endpoints(&app).await;
        let current = app.klippy.state().0;
        if current == KlippyState::Ready {
            verify_requirements(&app).await;
            let agent_methods = app.extensions.remote_methods();
            let own = crate::actions::remote_methods(&app);
            for method in own.into_iter().chain(agent_methods.iter().map(String::as_str)) {
                register_remote_method(&app, method).await;
            }
            app.klippy.lock().initializing = false;
            tracing::info!("Klippy ready");
            app.send_event(Event::KlippyReady);
            if app.klippy.state().0 == KlippyState::Shutdown {
                app.send_event(Event::KlippyShutdown);
            }
        } else {
            let (s, msg) = app.klippy.state();
            app.klippy.lock().initializing = false;
            tracing::info!("Klippy state {}: {msg}", s.as_str());
            if s == KlippyState::Shutdown && state != KlippyState::Shutdown {
                app.send_event(Event::KlippyShutdown);
            }
        }
        return;
    }
}

async fn register_klippy_endpoints(app: &Arc<App>) {
    let Ok(result) = app.klippy.request("list_endpoints", json!({}), None).await else { return };
    let endpoints = result.get("endpoints").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut registry = app.registry.write().expect("registry lock");
    for ep in endpoints.iter().filter_map(Value::as_str) {
        if !RESERVED_ENDPOINTS.contains(&ep) {
            registry.register_remote(ep, handler(remote_request));
        }
    }
}

async fn verify_requirements(app: &Arc<App>) {
    let Ok(list) = app.klippy.request("objects/list", json!({}), None).await else {
        tracing::info!("Unable to retrieve Klipper Object List");
        return;
    };
    let objects: Vec<&str> =
        list["objects"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let missing: Vec<String> =
        REQUIRED_OBJECTS.iter().filter(|o| !objects.contains(o)).map(|o| o.to_string()).collect();
    if !missing.is_empty() {
        app.add_warning(format!(
            "Unable to detect these printer objects: {}. Add the sections to printer.cfg for full function.",
            missing.iter().map(|m| format!("[{m}]")).collect::<Vec<_>>().join(", ")
        ));
    }
    let has_vsd = !missing.iter().any(|m| m == "virtual_sdcard");
    app.klippy.lock().missing_reqs = missing;
    let query_objs = if objects.contains(&"toolhead") {
        json!({"objects": {"configfile": null, "toolhead": null}})
    } else {
        json!({"objects": {"configfile": null}})
    };
    if let Ok(res) = app.klippy.request("objects/query", query_objs, None).await {
        let status = &res["status"];
        if has_vsd && let Some(path) = status["configfile"]["config"]["virtual_sdcard"]["path"].as_str() {
            app.klippy.lock().sdcard_path = Some(path.to_owned());
        }
        if let Some(cfg) = build_estimator_config(status) {
            write_estimator_config(&app.paths.data, &cfg);
        }
    }
}

/// Builds a `klipper_estimator` JSON config from Klippy's `configfile.settings` and `toolhead`
/// status, matching `klipper_estimator dump-config`'s schema without requiring HTTP access.
pub fn build_estimator_config(status: &Value) -> Option<Value> {
    let settings = &status["configfile"]["settings"];
    let printer = &settings["printer"];
    let toolhead = &status["toolhead"];

    let max_velocity = toolhead["max_velocity"].as_f64().or_else(|| printer["max_velocity"].as_f64())?;
    let max_acceleration = toolhead["max_accel"].as_f64().or_else(|| printer["max_accel"].as_f64())?;
    let square_corner_velocity = toolhead["square_corner_velocity"]
        .as_f64()
        .or_else(|| printer["square_corner_velocity"].as_f64())
        .unwrap_or(5.0);

    let extruder_name = toolhead["extruder"].as_str().unwrap_or("extruder");
    let extruder = &settings[extruder_name];
    let instant_corner_velocity = extruder["instantaneous_corner_velocity"].as_f64().unwrap_or(1.0);
    let mm_per_arc_segment = settings["gcode_arcs"]["resolution"].as_f64().unwrap_or(0.1);

    let mut move_checkers = Vec::new();
    let max_z_vel = printer["max_z_velocity"].as_f64();
    let max_z_acc = printer["max_z_accel"].as_f64();
    if max_z_vel.is_some() || max_z_acc.is_some() {
        move_checkers.push(json!({
            "axis_limiter": {
                "axis": [0.0, 0.0, 1.0],
                "max_velocity": max_z_vel.unwrap_or(max_velocity),
                "max_accel": max_z_acc.unwrap_or(max_acceleration),
            }
        }));
    }
    let max_e_vel = extruder["max_extrude_only_velocity"].as_f64();
    let max_e_acc = extruder["max_extrude_only_accel"].as_f64();
    if max_e_vel.is_some() || max_e_acc.is_some() {
        move_checkers.push(json!({
            "extruder_limiter": {
                "max_velocity": max_e_vel.unwrap_or(max_velocity),
                "max_accel": max_e_acc.unwrap_or(max_acceleration),
            }
        }));
    }

    let mut cfg = Map::new();
    cfg.insert("max_velocity".into(), json!(max_velocity));
    cfg.insert("max_acceleration".into(), json!(max_acceleration));
    if let Some(mcr) = toolhead["minimum_cruise_ratio"].as_f64().or_else(|| printer["minimum_cruise_ratio"].as_f64()) {
        cfg.insert("minimum_cruise_ratio".into(), json!(mcr));
    } else if let Some(matd) =
        toolhead["max_accel_to_decel"].as_f64().or_else(|| printer["max_accel_to_decel"].as_f64())
    {
        cfg.insert("max_accel_to_decel".into(), json!(matd));
    } else {
        cfg.insert("minimum_cruise_ratio".into(), json!(0.5));
    }
    cfg.insert("square_corner_velocity".into(), json!(square_corner_velocity));
    cfg.insert("instant_corner_velocity".into(), json!(instant_corner_velocity));
    cfg.insert("mm_per_arc_segment".into(), json!(mm_per_arc_segment));
    cfg.insert("move_checkers".into(), Value::Array(move_checkers));

    if let Some(fw) = settings["firmware_retraction"].as_object() {
        let mut fw_out = Map::new();
        for key in ["retract_length", "retract_speed", "unretract_extra_length", "unretract_speed"] {
            if let Some(v) = fw.get(key).and_then(Value::as_f64) {
                fw_out.insert(key.to_owned(), json!(v));
            }
        }
        if !fw_out.is_empty() {
            cfg.insert("firmware_retraction".into(), Value::Object(fw_out));
        }
    }

    Some(Value::Object(cfg))
}

fn write_estimator_config(data: &std::path::Path, cfg: &Value) {
    let dir = data.join("tools/klipper_estimator");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!("Unable to create {}: {e}", dir.display());
        return;
    }
    let dest = dir.join("default_estimator_cfg.json");
    let tmp = dir.join(".default_estimator_cfg.json.tmp");
    let Ok(bytes) = serde_json::to_vec_pretty(cfg) else { return };
    if let Err(e) = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, &dest)) {
        tracing::warn!("Unable to write {}: {e}", dest.display());
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Handles a `printer.*` method that Klippy provides.
async fn remote_request(app: Arc<App>, req: Request) -> ApiResult {
    if !app.klippy.is_connected() {
        return Err(ApiError::new(503, "Klippy Host not connected"));
    }
    if req.endpoint == "objects/subscribe" {
        let Some(conn) = req.conn.filter(|_| req.transport == Transport::Websocket) else {
            return Err(ApiError::bad_request("No connection associated with subscription request"));
        };
        let objects = match req.args.get("objects") {
            Some(Value::Object(m)) => m.clone(),
            None => Map::new(),
            Some(_) => return Err(ApiError::bad_request("Invalid argument")),
        };
        return app.klippy.subscribe(&app, Subscriber::Conn(conn), objects).await;
    }
    if req.endpoint == "gcode/script"
        && let Some(script) = req.args.get("script").and_then(Value::as_str)
        && !script.is_empty()
    {
        app.send_event(Event::GcodeReceived(script.to_owned()));
    }
    app.klippy.request(&req.endpoint, Value::Object(req.args.0), None).await
}

/// Runs a gcode script through Klippy, as `klippy_apis.run_gcode` does.
pub async fn run_gcode(app: &Arc<App>, script: &str) -> ApiResult {
    app.send_event(Event::GcodeReceived(script.to_owned()));
    app.klippy.request("gcode/script", json!({"script": script}), None).await
}

pub fn register_endpoints(app: &Arc<App>) {
    let mut r = app.registry.write().expect("registry lock");
    let post = &[RequestType::Post];
    r.register("/printer/print/pause", post, Transports::All, handler(|app, _| klippy_call(app, "pause_resume/pause")));
    r.register(
        "/printer/print/resume",
        post,
        Transports::All,
        handler(|app, _| klippy_call(app, "pause_resume/resume")),
    );
    r.register(
        "/printer/print/cancel",
        post,
        Transports::All,
        handler(|app, _| klippy_call(app, "pause_resume/cancel")),
    );
    r.register("/printer/print/start", post, Transports::All, handler(print_start));
    r.register("/printer/restart", post, Transports::All, handler(|app, _| restart(app, "RESTART")));
    r.register("/printer/firmware_restart", post, Transports::All, handler(|app, _| restart(app, "FIRMWARE_RESTART")));
}

async fn klippy_call(app: Arc<App>, endpoint: &'static str) -> ApiResult {
    app.klippy.request(endpoint, json!({}), None).await
}

async fn print_start(app: Arc<App>, req: Request) -> ApiResult {
    let filename = req.args.str("filename")?;
    let user = req.access.user.as_deref().unwrap_or(crate::access::TRUSTED_USER);
    start_print_as(&app, &filename, user).await
}

/// Starts printing a file from the gcodes folder.
pub async fn start_print(app: &Arc<App>, filename: &str) -> ApiResult {
    start_print_as(app, filename, crate::access::TRUSTED_USER).await
}

async fn start_print_as(app: &Arc<App>, filename: &str, user: &str) -> ApiResult {
    let filename = filename.strip_prefix('/').unwrap_or(filename);
    // Run any on-print processors synchronously if they haven't run on this file yet.
    crate::files::process_for_print(app, filename).await;
    // A file handled by a format processor or a cached processed gcode is printed from
    // `.cache/<filename>.gcode`, which Klipper reports under the file's own name (map_printed_names).
    let printed = if app.files.processors.for_path(filename).is_some() || app.files.cache_path(filename).is_file() {
        let gcode = crate::files::printable_gcode(app, filename)
            .await
            .map_err(|e| ApiError::bad_request(format!("{filename} can't be printed: {e}")))?;
        if gcode == app.files.cache_path(filename) {
            crate::files::processors::cache_name(filename)
        } else {
            filename.to_owned()
        }
    } else {
        filename.to_owned()
    };
    let name = printed.replace('"', "\\\"");
    tracing::info!("Requesting Job Start, filename = {name}");
    let result = run_gcode(app, &format!("SDCARD_PRINT_FILE FILENAME=\"{name}\"")).await;
    crate::history::job_requested(app, user).await;
    result
}

async fn restart(app: Arc<App>, gcode: &str) -> ApiResult {
    match run_gcode(&app, gcode).await {
        Err(e) if e.message == "Klippy Disconnected" => Ok(json!("ok")),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::server::{Paths, Peer};

    #[tokio::test]
    async fn status_updates_go_to_each_subscriber_once_and_fill_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("x.conf"),
            log_file: None,
            database: None,
        };
        let app = App::new(Config::parse("[server]\n").unwrap(), paths).unwrap();
        let mut events = app.events.subscribe();
        let client = |_| {
            let (tx, rx) = mpsc::unbounded_channel();
            (app.add_client(tx, Peer::default(), crate::auth::Access::default()), rx)
        };
        let ((a, mut a_rx), (b, mut b_rx), (c, mut c_rx)) = (client(0), client(1), client(2));
        {
            let mut i = app.klippy.lock();
            let all = json!({"extruder": null}).as_object().cloned().unwrap();
            i.subscriptions.insert(Subscriber::Conn(a), all.clone());
            i.subscriptions.insert(Subscriber::Conn(b), all);
            i.subscriptions.insert(Subscriber::Conn(c), json!({"extruder": ["target"]}).as_object().cloned().unwrap());
            i.subscriptions.insert(Subscriber::Host, json!({"print_stats": null}).as_object().cloned().unwrap());
        }
        let update = |status: Value| app.klippy.process_status_update(&app, 1.5, status.as_object().cloned().unwrap());

        update(json!({"extruder": {"temperature": 20.0, "target": 0.0}, "heater_bed": {"temperature": 30.0}}));
        let text = a_rx.try_recv().unwrap();
        assert_eq!(b_rx.try_recv().unwrap(), text);
        let msg: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(msg["params"], json!([{"extruder": {"temperature": 20.0, "target": 0.0}}, 1.5]));
        let msg: Value = serde_json::from_str(&c_rx.try_recv().unwrap()).unwrap();
        assert_eq!(msg["params"][0], json!({"extruder": {"target": 0.0}}));
        // Sensors aren't events; only print_stats is.
        assert!(events.try_recv().is_err());

        update(json!({"extruder": {"temperature": 21.0}, "print_stats": {"state": "printing"}}));
        assert!(c_rx.try_recv().is_err(), "c asked only for the target");
        match events.try_recv().unwrap() {
            Event::PrintStats(ps) => assert_eq!(ps["state"], "printing"),
            _ => panic!("expected print_stats"),
        }
        assert_eq!(app.klippy.cached("extruder").unwrap(), json!({"temperature": 21.0, "target": 0.0}));
        assert_eq!(app.klippy.cached("heater_bed").unwrap(), json!({"temperature": 30.0}));
    }

    #[tokio::test]
    async fn failed_subscribe_keeps_previous_subscription() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("x.conf"),
            log_file: None,
            database: None,
        };
        let app = App::new(Config::parse("[server]\n").unwrap(), paths).unwrap();
        let host_sub = json!({"webhooks": null}).as_object().cloned().unwrap();
        let conn_sub = json!({"extruder": null}).as_object().cloned().unwrap();
        {
            let mut i = app.klippy.lock();
            i.subscriptions.insert(Subscriber::Host, host_sub.clone());
            i.subscriptions.insert(Subscriber::Conn(1), conn_sub.clone());
        }

        // Klippy is disconnected, so `objects/subscribe` fails; existing subscriptions must stay.
        let new_host = json!({"fan": null}).as_object().cloned().unwrap();
        assert!(app.klippy.subscribe_host(&app, new_host).await.is_err());
        assert_eq!(app.klippy.lock().subscriptions.get(&Subscriber::Host), Some(&host_sub));

        let new_conn = json!({"heater_bed": null}).as_object().cloned().unwrap();
        assert!(app.klippy.subscribe(&app, Subscriber::Conn(1), new_conn).await.is_err());
        assert_eq!(app.klippy.lock().subscriptions.get(&Subscriber::Conn(1)), Some(&conn_sub));
    }

    #[tokio::test]
    async fn print_start_records_authenticated_user() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("x.conf"),
            log_file: None,
            database: None,
        };
        let app = App::new(Config::parse("[server]\n").unwrap(), paths).unwrap();
        crate::job_state::start(&app);
        crate::history::start(&app);
        // Yield so `job_state` and `history` subscribe before we send `PrintStats`.
        tokio::task::yield_now().await;

        let req = Request {
            endpoint: "/printer/print/start".into(),
            kind: RequestType::Post,
            args: crate::api::Args(json!({"filename": "benchy.gcode"}).as_object().unwrap().clone()),
            transport: Transport::Http,
            conn: None,
            access: crate::auth::Access::default().with_user("alice", crate::auth::Role::Operator),
        };
        let _ = print_start(app.clone(), req).await;
        app.send_event(Event::PrintStats(
            json!({"state": "printing", "filename": "benchy.gcode"}).as_object().unwrap().clone(),
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;

        let mut users = Vec::new();
        app.database
            .history_scan(false, |_, row| {
                if let Some(u) = row.get("user").and_then(Value::as_str) {
                    users.push(u.to_owned());
                }
                true
            })
            .unwrap();
        assert_eq!(users, ["alice"]);
    }

    #[test]
    fn builds_and_writes_estimator_config_from_klippy_status() {
        let status = json!({
            "configfile": {
                "settings": {
                    "printer": {
                        "max_velocity": 300.0,
                        "max_accel": 1500.0,
                        "max_z_velocity": 15.0,
                        "max_z_accel": 200.0,
                        "minimum_cruise_ratio": 0.5,
                        "square_corner_velocity": 5.0
                    },
                    "extruder": {
                        "instantaneous_corner_velocity": 1.5,
                        "max_extrude_only_velocity": 120.0,
                        "max_extrude_only_accel": 1250.0
                    },
                    "gcode_arcs": {
                        "resolution": 0.25
                    },
                    "firmware_retraction": {
                        "retract_length": 0.8,
                        "retract_speed": 35.0,
                        "unretract_extra_length": 0.0,
                        "unretract_speed": 30.0
                    }
                }
            },
            "toolhead": {
                "extruder": "extruder",
                "max_velocity": 350.0,
                "max_accel": 2000.0,
                "minimum_cruise_ratio": 0.4,
                "square_corner_velocity": 6.0
            }
        });
        let cfg = build_estimator_config(&status).unwrap();
        assert_eq!(cfg["max_velocity"], json!(350.0));
        assert_eq!(cfg["max_acceleration"], json!(2000.0));
        assert_eq!(cfg["minimum_cruise_ratio"], json!(0.4));
        assert_eq!(cfg["square_corner_velocity"], json!(6.0));
        assert_eq!(cfg["instant_corner_velocity"], json!(1.5));
        assert_eq!(cfg["mm_per_arc_segment"], json!(0.25));
        assert_eq!(cfg["move_checkers"][0]["axis_limiter"]["max_velocity"], json!(15.0));
        assert_eq!(cfg["move_checkers"][1]["extruder_limiter"]["max_accel"], json!(1250.0));
        assert_eq!(cfg["firmware_retraction"]["retract_length"], json!(0.8));

        let dir = tempfile::tempdir().unwrap();
        write_estimator_config(dir.path(), &cfg);
        let written: Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("tools/klipper_estimator/default_estimator_cfg.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(written, cfg);
    }
}
