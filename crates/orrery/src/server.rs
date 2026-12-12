//! The application: shared state, the event bus, websocket clients, JSON-RPC dispatch, and the
//! `server.*` endpoints that don't belong to a component.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::Result;
use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, mpsc};

use crate::api::{
    Answer, ApiError, ApiResult, Args, ConnId, Registry, Request, RequestType, Transport, Transports, handler,
};
use crate::auth::Access;
use crate::config::Config;
use crate::data_store::DataStore;
use crate::database::Database;
use crate::files::FileManager;
use crate::job_state::JobState;
use crate::klippy::Klippy;

/// The API version orrery reports. It's Moonraker's, since orrery serves the same API.
pub const API_VERSION: [u32; 3] = [1, 5, 0];

/// Where orrery keeps its files, from `-d`, `-c`, `-l`, and `--database`.
#[derive(Debug, Clone)]
pub struct Paths {
    pub data: PathBuf,
    pub config_file: PathBuf,
    /// orrery's own log file, or `None` with `-n`.
    pub log_file: Option<PathBuf>,
    /// Database folder override from `--database`.
    pub database: Option<PathBuf>,
}

impl Paths {
    pub fn config_dir(&self) -> PathBuf {
        self.data.join("config")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.data.join("logs")
    }
    pub fn gcodes_dir(&self) -> PathBuf {
        self.data.join("gcodes")
    }
    pub fn database_dir(&self) -> PathBuf {
        self.database.clone().unwrap_or_else(|| self.data.join("database"))
    }
    pub fn backup_dir(&self) -> PathBuf {
        self.data.join("backup/database")
    }
}

/// Internal events, after Moonraker's `server.send_event`.
#[derive(Debug, Clone)]
pub enum Event {
    KlippyReady,
    KlippyShutdown,
    KlippyDisconnected,
    /// A line of gcode output from Klippy.
    GcodeResponse(String),
    /// A gcode script sent to Klippy.
    GcodeReceived(String),
    /// Changed `print_stats` fields, from orrery's own subscription
    /// ([`crate::klippy::Subscriber::Host`]). Other objects in that subscription, such as the
    /// sensors, aren't sent as events: readers take them from the cache, so they don't wake
    /// every task that follows events several times a second.
    PrintStats(Map<String, Value>),
}

/// Outgoing message sender for a connected client.
#[derive(Clone)]
pub enum ClientTx {
    Bounded(mpsc::Sender<String>),
    Unbounded(mpsc::UnboundedSender<String>),
}

impl From<mpsc::Sender<String>> for ClientTx {
    fn from(tx: mpsc::Sender<String>) -> Self {
        Self::Bounded(tx)
    }
}

impl From<mpsc::UnboundedSender<String>> for ClientTx {
    fn from(tx: mpsc::UnboundedSender<String>) -> Self {
        Self::Unbounded(tx)
    }
}

impl ClientTx {
    /// Queues a message without blocking; drops it if a bounded client queue is full.
    fn try_send(&self, msg: String) -> bool {
        match self {
            Self::Bounded(tx) => tx.try_send(msg).is_ok(),
            Self::Unbounded(tx) => tx.send(msg).is_ok(),
        }
    }
}

struct Client {
    tx: ClientTx,
    identity: Option<Value>,
    peer: Peer,
    access: crate::auth::Access,
    /// The access without a user logged in, which the connection goes back to on logout.
    base: crate::auth::Access,
    /// The broadcast notifications an agent asked for with `orrery.agent.set_notifications`,
    /// such as `notify_klippy_ready`. `None` is all of them, as in Moonraker.
    notifications: Option<std::collections::HashSet<String>>,
}

impl Client {
    fn wants(&self, method: &str) -> bool {
        self.notifications.as_ref().is_none_or(|n| n.contains(method))
    }
}

/// What orrery knows about the other end of a connection.
#[derive(Debug, Clone, Copy, Default)]
pub struct Peer {
    /// Connected over the unix socket.
    pub unix: bool,
    /// The connecting process's user id, from the unix socket.
    pub uid: Option<u32>,
    /// The connecting process's id, from the unix socket.
    pub pid: Option<u32>,
}

pub struct App {
    pub config: Config,
    pub paths: Paths,
    pub registry: RwLock<Registry>,
    clients: Mutex<HashMap<ConnId, Client>>,
    next_conn: AtomicU64,
    pub events: broadcast::Sender<Event>,
    pub klippy: Klippy,
    pub database: Database,
    pub files: FileManager,
    pub data_store: DataStore,
    pub job_state: JobState,
    pub job_queue: crate::job_queue::JobQueue,
    pub machine: crate::machine::Machine,
    pub proc_stats: crate::proc_stats::ProcStats,
    pub webcams: crate::webcam::Webcams,
    pub history: crate::history::History,
    pub cors: crate::access::Cors,
    pub auth: crate::auth::Auth,
    pub keys: crate::keys::Keys,
    /// Orrery's own edits to `orrery.toml`, such as creating a key.
    pub config_edits: crate::config_edit::ConfigEdits,
    pub users: crate::users::Users,
    pub compat: crate::compat::MoonrakerCompat,
    pub presets: crate::presets::Presets,
    /// `[octoprint_compat]`, when the config has it.
    pub octoprint: Option<crate::octoprint::OctoPrint>,
    /// `[avahi]` (or `[zeroconf]` in `moonraker.conf`), when enabled.
    pub avahi: Option<crate::avahi::Avahi>,
    pub extensions: crate::extensions::Extensions,
    pub agents: crate::agents::Agents,
    pub actions: crate::actions::Actions,
    pub buttons: Vec<crate::buttons::Button>,
    pub metrics: crate::metrics::Metrics,
    warnings: Mutex<Vec<String>>,
    /// Each connected agent's own warnings, from `orrery.agent.set_warnings`.
    agent_warnings: Mutex<std::collections::BTreeMap<String, Vec<String>>>,
    /// A connected agent of orrery's own whose version isn't orrery's.
    version_warnings: Mutex<std::collections::BTreeMap<String, String>>,
    /// Set when a client asks orrery to restart; `main` waits for it beside the stop signals.
    pub restart: tokio::sync::Notify,
    /// Set when orrery begins shutting down so open WebSocket connections close promptly.
    pub shutdown: tokio::sync::watch::Sender<bool>,
}

/// Moonraker's names for the components orrery implements, as `server.info` lists them.
const COMPONENTS: &[&str] = &[
    "application",
    "websockets",
    "klippy_connection",
    "database",
    "file_manager",
    "klippy_apis",
    "machine",
    "data_store",
    "proc_stats",
    "job_state",
    "job_queue",
    "history",
    "webcam",
    "extensions",
    "authorization",
];

/// How long a call to a known agent waits for the agent to connect, and for a connected agent
/// to register what the call names, counted from when it connected.
const AGENT_START_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

impl App {
    /// Waits, for up to [`AGENT_START_WAIT`], while `unregistered` names a known agent that
    /// hasn't registered the call yet: it may still be starting. Orrery can't know what an
    /// agent will register, so a name the agent never registers waits out the window too.
    async fn wait_for_agent(&self, unregistered: impl Fn(&Registry) -> Option<String>) {
        let start = std::time::Instant::now();
        loop {
            let Some(agent) = unregistered(&self.registry.read().expect("registry lock")) else { return };
            if !self.agents.is_configured(&agent) {
                return;
            }
            let deadline = match self.extensions.connected_at(&agent) {
                Some(at) => (at + AGENT_START_WAIT).min(start + AGENT_START_WAIT),
                None => start + AGENT_START_WAIT,
            };
            if std::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// Hands a client's reply to a call orrery sent it to the call, at once. The read loops
    /// call this before they read the next message, so a reply that comes just before the
    /// connection closes reaches its call before the close fails it. Returns false for
    /// anything else, which goes to `dispatch_jsonrpc`.
    pub fn take_reply(&self, text: &str, conn: ConnId) -> bool {
        // A request always names its method, so only a message without one is parsed here.
        if text.contains("\"method\"") {
            return false;
        }
        let Ok(obj @ Value::Object(_)) = serde_json::from_str::<Value>(text) else { return false };
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || obj.get("method").is_some() {
            return false;
        }
        crate::extensions::resolve_response(self, conn, &obj);
        true
    }

    /// The endpoint a JSON-RPC method names, after waiting for an agent that's starting.
    pub async fn find_method(&self, method: &str) -> Option<(crate::api::Endpoint, RequestType)> {
        self.wait_for_agent(|r| r.unregistered_agent_method(method)).await;
        self.registry.read().expect("registry lock").by_method(method)
    }

    /// The endpoint an HTTP path names, after waiting for an agent that's starting.
    pub async fn find_path(&self, path: &str) -> Option<crate::api::Endpoint> {
        self.wait_for_agent(|r| r.unregistered_agent_path(path)).await;
        self.registry.read().expect("registry lock").by_path(path)
    }

    pub fn new(config: Config, paths: Paths) -> Result<Arc<Self>> {
        let (events, _) = broadcast::channel(1024);
        let server = config.section("server");
        let socket = server.get_str("klippy_uds_address", &paths.data.join("comms/klippy.sock").to_string_lossy());
        drop(server);
        config.record_moonraker_options()?;
        let database = Database::open(&config, &paths)?;
        let compat = crate::compat::MoonrakerCompat::new(&config)?;
        compat.log_settings();
        let presets = crate::presets::Presets::from_config(&config, compat.enabled)?;
        let files = FileManager::new(&config, &paths, &presets)?;
        let machine = crate::machine::Machine::new(&config, &paths)?;
        let data_store = DataStore::new(&config)?;
        let metrics = crate::metrics::Metrics::new(&config)?;
        let webcams = crate::webcam::Webcams::new(&config, &paths)?;
        let job_queue = crate::job_queue::JobQueue::new(&config)?;
        let (auth, mut warnings) = crate::auth::Auth::new(&config)?;
        let (cors, cors_warnings) = crate::access::Cors::new(&config, auth.trusted_networks());
        warnings.extend(cors_warnings);
        auth.log_settings();
        let exe = std::env::current_exe().ok();
        let (agents, agent_warnings) = crate::agents::Agents::new(&config, exe.as_deref().and_then(Path::parent))?;
        for w in &agent_warnings {
            tracing::warn!("{w}");
        }
        warnings.extend(agent_warnings);
        let (buttons, converted, mut action_warnings) = crate::buttons::from_config(&config);
        let (actions, more) = crate::actions::Actions::new(&config, &agents, converted);
        action_warnings.extend(more);
        action_warnings.extend(crate::buttons::check_names(&buttons, &actions));
        for w in &action_warnings {
            tracing::warn!("{w}");
        }
        warnings.extend(action_warnings);
        let (octoprint, octoprint_warnings) =
            crate::octoprint::OctoPrint::new(&config, files.processors.handles_extension(".ufp"))?;
        for w in &octoprint_warnings {
            tracing::warn!("{w}");
        }
        warnings.extend(octoprint_warnings);
        let (avahi, avahi_warnings) = crate::avahi::Avahi::new(&config, &paths)?;
        for w in &avahi_warnings {
            tracing::warn!("{w}");
        }
        warnings.extend(avahi_warnings);
        let keys = crate::keys::Keys::new(&config, &agents, &compat, &database)?;
        keys.log_settings();
        let config_edits = crate::config_edit::ConfigEdits::new(&config)?;
        if !config_edits.enabled() {
            tracing::info!(target: "orrery::auth", "Orrery doesn't edit orrery.toml: [server] config_edits is false");
        }
        let users = crate::users::Users::new(&config, |name| keys.exists(name), &database)?;
        users.log_settings();
        // Connection ids look like Moonraker's (Python object ids): large numbers.
        let base = 0x7f00_0000_0000 + (std::process::id() as u64) * 0x1000;
        let app = Arc::new(Self {
            klippy: Klippy::new(PathBuf::from(socket)),
            config,
            paths,
            registry: RwLock::new(Registry::default()),
            clients: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(base),
            events,
            database,
            files,
            data_store,
            job_state: JobState::default(),
            job_queue,
            machine,
            proc_stats: crate::proc_stats::ProcStats::default(),
            webcams,
            history: crate::history::History::default(),
            cors,
            auth,
            keys,
            config_edits,
            users,
            compat,
            presets,
            octoprint,
            avahi,
            extensions: crate::extensions::Extensions::default(),
            agents,
            actions,
            buttons,
            metrics,
            warnings: Mutex::new(warnings),
            agent_warnings: Mutex::default(),
            version_warnings: Mutex::default(),
            restart: tokio::sync::Notify::new(),
            shutdown: tokio::sync::watch::channel(false).0,
        });
        app.register_endpoints();
        crate::klippy::register_endpoints(&app);
        crate::database::register_endpoints(&app);
        crate::data_store::register_endpoints(&app);
        crate::files::register_endpoints(&app);
        crate::access::register_endpoints(&app);
        crate::machine::register_endpoints(&app);
        crate::proc_stats::register_endpoints(&app);
        crate::job_queue::register_endpoints(&app);
        crate::webcam::register_endpoints(&app);
        crate::extensions::register_endpoints(&app);
        crate::agents::register_endpoints(&app);
        crate::history::register_endpoints(&app);
        crate::actions::register_endpoints(&app);
        if app.octoprint.is_some() {
            crate::octoprint::register_endpoints(&app);
        }
        // Last, so it sees every built-in method when it checks the maps.
        crate::agents::start(&app);
        let action_warnings = app.actions.check(&app.registry.read().expect("registry lock"));
        for w in action_warnings {
            app.add_warning(w);
        }
        Ok(app)
    }

    /// Starts the background tasks: the Klippy connection, notifications, and stores.
    pub fn start(self: &Arc<Self>) {
        tokio::spawn(crate::klippy::run(self.clone()));
        tokio::spawn(forward_notifications(self.clone()));
        crate::database::start(self);
        crate::data_store::start(self);
        crate::files::start(self);
        crate::history::start(self);
        crate::job_state::start(self);
        crate::job_queue::start(self);
        crate::machine::start(self);
        crate::proc_stats::start(self);
        crate::webcam::start(self);
        crate::metrics::start(self);
        crate::avahi::start(self);
    }

    pub fn add_warning(&self, message: impl Into<String>) {
        let message = message.into();
        tracing::warn!("{message}");
        self.warnings.lock().expect("warnings lock").push(message);
    }

    /// Replaces an agent's own warnings, and logs the ones it didn't have before. An empty list
    /// clears them, as the agent's disconnecting does.
    pub fn set_agent_warnings(&self, agent: &str, warnings: Vec<String>) {
        let mut all = self.agent_warnings.lock().expect("agent warnings lock");
        let old = all.remove(agent).unwrap_or_default();
        for w in warnings.iter().filter(|w| !old.contains(w)) {
            tracing::warn!("Agent {agent}: {w}");
        }
        if !warnings.is_empty() {
            all.insert(agent.to_owned(), warnings);
        }
    }

    /// Sets or clears the warning for an agent of orrery's own of another version, and logs a
    /// new one.
    pub fn set_version_warning(&self, agent: &str, warning: Option<String>) {
        let mut all = self.version_warnings.lock().expect("version warnings lock");
        match warning {
            Some(w) => {
                if all.get(agent) != Some(&w) {
                    tracing::warn!("{w}");
                }
                all.insert(agent.to_owned(), w);
            }
            None => {
                all.remove(agent);
            }
        }
    }

    pub fn send_event(&self, event: Event) {
        // An error only means nobody is listening yet.
        let _ = self.events.send(event);
    }

    // *** Websocket clients ***

    pub fn add_client(&self, tx: impl Into<ClientTx>, peer: Peer, access: crate::auth::Access) -> ConnId {
        let id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        self.clients.lock().expect("clients lock").insert(
            id,
            Client { tx: tx.into(), identity: None, peer, base: access.clone(), access, notifications: None },
        );
        id
    }

    /// What a connection may do.
    pub fn client_access(&self, id: ConnId) -> crate::auth::Access {
        self.clients.lock().expect("clients lock").get(&id).map(|c| c.access.clone()).unwrap_or_default()
    }

    /// Takes away the rights a key gave, from every connection that used it: after a rotation
    /// or a deletion. `what` is what happened to the key, such as "rotated".
    pub fn revoke_key(&self, name: &str, what: &str) {
        for (id, c) in self.clients.lock().expect("clients lock").iter_mut() {
            if c.access.key.as_deref() == Some(name) {
                tracing::info!(target: "orrery::auth", "Connection {id} loses the rights of key {name}, which was {what}");
                c.access = crate::auth::Access {
                    client: c.access.client.clone(),
                    ..crate::auth::Access::none(format!("key {name} was {what}"))
                };
                c.base = c.access.clone();
            }
        }
    }

    /// Gives every connection that used a key the key's new role, higher or lower. A user
    /// logged in on the connection keeps their login, which adds their own role.
    pub fn set_key_role(&self, name: &str, role: crate::auth::Role) {
        for (id, c) in self.clients.lock().expect("clients lock").iter_mut() {
            if c.base.key.as_deref() != Some(name) {
                continue;
            }
            tracing::info!(target: "orrery::auth", "Connection {id} has the role {role} now, from key {name}");
            c.base.role = Some(role);
            c.access = match c.access.user.clone() {
                Some(user) => match self.users.role_of(&user) {
                    Ok(r) if c.access.from_proxy => c.base.with_proxy_user(&user, r),
                    Ok(r) => c.base.with_user(&user, r),
                    Err(_) => c.base.clone(),
                },
                None => c.base.clone(),
            };
        }
    }

    /// Logs a user in on a connection: its rights become the higher of its own and the user's.
    pub fn set_client_user(&self, id: ConnId, name: &str, role: crate::auth::Role) {
        if let Some(c) = self.clients.lock().expect("clients lock").get_mut(&id) {
            c.access = c.base.with_user(name, role);
        }
    }

    /// Takes a user's rights from every connection they're logged in on, except `keep`: after a
    /// logout, a deletion, or a new password. Returns how many lost them.
    pub fn revoke_user(&self, name: &str, keep: Option<ConnId>, why: &str) -> usize {
        let mut count = 0;
        for (id, c) in self.clients.lock().expect("clients lock").iter_mut() {
            if c.access.user.as_deref() == Some(name) && Some(*id) != keep {
                tracing::info!(target: "orrery::auth", "Connection {id} is no longer logged in as {name}: {why}");
                c.access = c.base.clone();
                count += 1;
            }
        }
        count
    }

    /// Gives a connection new rights: from a key it sent, or an agent name it claimed.
    /// Gives a connection new rights. It's still the same client, so the log keeps naming it.
    pub fn set_client_access(&self, id: ConnId, mut access: crate::auth::Access) {
        if let Some(c) = self.clients.lock().expect("clients lock").get_mut(&id) {
            if access.client.is_empty() {
                access.client = c.access.client.clone();
            }
            c.base = access.clone();
            c.access = access;
        }
    }

    pub fn client_peer(&self, id: ConnId) -> Peer {
        self.clients.lock().expect("clients lock").get(&id).map(|c| c.peer).unwrap_or_default()
    }

    pub fn remove_client(&self, id: ConnId) {
        crate::extensions::remove_connection(self, id);
        self.clients.lock().expect("clients lock").remove(&id);
        self.klippy.remove_subscription(crate::klippy::Subscriber::Conn(id));
    }

    /// What a client sent in `server.connection.identify`: name, version, type, and url.
    pub fn client_identity(&self, id: ConnId) -> Option<Value> {
        self.clients.lock().expect("clients lock").get(&id)?.identity.clone()
    }

    /// The name a client gave in `server.connection.identify`.
    pub fn client_name(&self, id: ConnId) -> Option<String> {
        let clients = self.clients.lock().expect("clients lock");
        let identity = clients.get(&id)?.identity.as_ref()?;
        identity["name"].as_str().map(str::to_owned)
    }

    pub fn client_count(&self) -> usize {
        self.clients.lock().expect("clients lock").len()
    }

    /// Connections from frontends and other clients, and from agents.
    pub fn client_counts(&self) -> (usize, usize) {
        let clients = self.clients.lock().expect("clients lock");
        let agents = clients.values().filter(|c| c.access.agent.is_some()).count();
        (clients.len() - agents, agents)
    }

    /// Limits the broadcast notifications a connection gets to `methods`, such as
    /// `notify_klippy_ready`. Its own subscription's updates and remote method calls still come.
    pub fn set_client_notifications(&self, id: ConnId, methods: std::collections::HashSet<String>) {
        if let Some(c) = self.clients.lock().expect("clients lock").get_mut(&id) {
            c.notifications = Some(methods);
        }
    }

    /// Sends `text`, the notification `name`, to each of `ids`, counted for `/metrics`.
    pub fn notify_conns(&self, ids: &[ConnId], name: &str, text: String) {
        let clients = self.clients.lock().expect("clients lock");
        let (mut frontends, mut agents) = (0, 0);
        for id in ids {
            if let Some(c) = clients.get(id)
                && c.tx.try_send(text.clone())
            {
                if c.access.agent.is_some() { agents += 1 } else { frontends += 1 }
            }
        }
        self.metrics.record_notification(name, text.len(), frontends, agents);
    }

    pub fn send_to(&self, id: ConnId, message: &Value) {
        if let Some(c) = self.clients.lock().expect("clients lock").get(&id) {
            let _ = c.tx.try_send(message.to_string());
        }
    }

    /// Sends `notify_<name>` to every client. `params` is left out when it's empty, as in
    /// Moonraker.
    pub fn notify(&self, name: &str, params: Vec<Value>) {
        let method = format!("notify_{name}");
        let mut msg = json!({"jsonrpc": "2.0", "method": method});
        if !params.is_empty() {
            msg["params"] = Value::Array(params);
        }
        let text = msg.to_string();
        let (mut frontends, mut agents) = (0, 0);
        for c in self.clients.lock().expect("clients lock").values() {
            if c.wants(&method) && c.tx.try_send(text.clone()) {
                if c.access.agent.is_some() { agents += 1 } else { frontends += 1 }
            }
        }
        self.metrics.record_notification(name, text.len(), frontends, agents);
    }

    /// Sends `notify_<name>` to every client except `except`, as Moonraker does for agent
    /// events.
    pub fn notify_except(&self, name: &str, params: Vec<Value>, except: ConnId) {
        let method = format!("notify_{name}");
        let mut msg = json!({"jsonrpc": "2.0", "method": method});
        if !params.is_empty() {
            msg["params"] = Value::Array(params);
        }
        let text = msg.to_string();
        let (mut frontends, mut agents) = (0, 0);
        for (id, c) in self.clients.lock().expect("clients lock").iter() {
            if *id != except && c.wants(&method) && c.tx.try_send(text.clone()) {
                if c.access.agent.is_some() { agents += 1 } else { frontends += 1 }
            }
        }
        self.metrics.record_notification(name, text.len(), frontends, agents);
    }

    // *** Dispatch ***

    /// Runs a JSON-RPC message (one request or a batch) and returns the reply, if any.
    pub async fn dispatch_jsonrpc(self: &Arc<Self>, text: &str, conn: Option<ConnId>) -> Option<String> {
        let parsed: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(_) => return Some(rpc_error(-32700, "Parse error", Value::Null).to_string()),
        };
        match parsed {
            Value::Array(items) => {
                let mut out = Vec::new();
                for item in items {
                    if let Some(r) = self.process_rpc(item, conn).await {
                        out.push(r);
                    }
                }
                (!out.is_empty()).then(|| format!("[{}]", out.join(",")))
            }
            obj => self.process_rpc(obj, conn).await,
        }
    }

    /// Calls a method for `access`, as a client with that access would: the method's own role
    /// check, its handler, and the audit line. Actions run their calls this way, so an action
    /// never does more than its caller could.
    pub async fn call_method(self: &Arc<Self>, access: &Access, method: &str, args: Map<String, Value>) -> ApiResult {
        let found = self.find_method(method).await;
        let Some((endpoint, kind)) = found else {
            return Err(ApiError::not_found(format!("Method {method} not found")));
        };
        let args = Args(args);
        if let Err(e) = crate::auth::authorize(self, access, &endpoint.endpoint, kind, &args) {
            self.auth.log_refusal(access, method, &e);
            return Err(e);
        }
        let audit_args = (kind != RequestType::Get).then(|| args.clone());
        let req = Request {
            endpoint: endpoint.endpoint.clone(),
            kind,
            args,
            transport: Transport::Websocket,
            conn: None,
            access: access.clone(),
        };
        let result = (endpoint.handler)(self.clone(), req).await;
        if let Some(args) = audit_args {
            let outcome = result.as_ref().map(|_| ()).map_err(|e| e.message.as_str());
            crate::auth::audit(self, access, &endpoint.endpoint, kind, &args, outcome);
        }
        result
    }

    /// Runs one JSON-RPC request, and returns the reply's text, if it has one.
    async fn process_rpc(self: &Arc<Self>, obj: Value, conn: Option<ConnId>) -> Option<String> {
        let id = obj.get("id").cloned().unwrap_or(Value::Null);
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(rpc_error(-32600, "Invalid Request", id).to_string());
        }
        // A message without a method is a client's reply to a call orrery sent it.
        let Some(method) = obj.get("method") else {
            if let Some(conn) = conn {
                crate::extensions::resolve_response(self, conn, &obj);
            }
            return None;
        };
        let Some(method) = method.as_str() else {
            return Some(rpc_error(-32600, "Invalid Request", id).to_string());
        };
        let started = std::time::Instant::now();
        let found = self.find_method(method).await;
        let Some((endpoint, kind)) = found else {
            self.metrics.record_request("other", "other", "websocket", 404, started.elapsed());
            return Some(rpc_error(-32601, "Method not found", id).to_string());
        };
        let args = match obj.get("params") {
            None => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            Some(_) => return Some(rpc_error(-32602, "Invalid params:", id).to_string()),
        };
        let args = Args(args);
        let access = conn.map(|c| self.client_access(c)).unwrap_or_default();
        let mut refused = false;
        let result = match crate::auth::authorize(self, &access, &endpoint.endpoint, kind, &args) {
            Ok(()) => {
                let audit_args = (kind != RequestType::Get).then(|| args.clone());
                let req = Request {
                    endpoint: endpoint.endpoint.clone(),
                    kind,
                    args,
                    transport: Transport::Websocket,
                    conn,
                    access: access.clone(),
                };
                let result = endpoint.answer(self.clone(), req).await;
                if let Some(args) = audit_args {
                    let outcome = result.as_ref().map(|_| ()).map_err(|e| e.message.as_str());
                    crate::auth::audit(self, &access, &endpoint.endpoint, kind, &args, outcome);
                }
                result
            }
            Err(e) => {
                self.auth.log_refusal(&access, method, &e);
                refused = true;
                Err(e)
            }
        };
        let code = result.as_ref().map_or_else(|e| e.status, |_| 200);
        self.metrics.record_request(&endpoint.endpoint, kind.as_str(), "websocket", code, started.elapsed());
        if id.is_null() {
            return None;
        }
        Some(match result {
            Ok(Answer::Value(v)) => {
                // Built from `v` itself: `json!` would copy it.
                let mut reply = Map::new();
                reply.insert("jsonrpc".into(), json!("2.0"));
                reply.insert("result".into(), v);
                reply.insert("id".into(), id);
                Value::Object(reply).to_string()
            }
            Ok(Answer::Json(text)) => format!(r#"{{"jsonrpc":"2.0","result":{text},"id":{id}}}"#),
            Err(e) => {
                // A refusal is logged by log_refusal, once per client and reason, with the client
                // named, and a failed login by the login. Logging each one here too would fill the
                // log with lines that don't say who.
                // An agent gets the error and decides what to log, such as the Spoolman agent
                // finding no active spool.
                if !refused && !matches!(e.status, 401 | 403) {
                    if access.agent.is_some() {
                        tracing::debug!(
                            "JSON-RPC Request Error - Requested Method: {method}, Code: {}, Message: {e}",
                            e.status
                        );
                    } else {
                        tracing::info!(
                            "JSON-RPC Request Error - Requested Method: {method}, Code: {}, Message: {e}",
                            e.status
                        );
                    }
                }
                let mut reply = rpc_error(e.jsonrpc_code(), &e.message, id);
                if let Some(data) = e.data {
                    reply["error"]["data"] = data;
                }
                reply.to_string()
            }
        })
    }

    fn register_endpoints(self: &Arc<Self>) {
        let mut r = self.registry.write().expect("registry lock");
        r.register("/server/info", &[RequestType::Get], Transports::All, handler(server_info));
        r.register("/server/config", &[RequestType::Get], Transports::All, handler(server_config));
        r.register(
            "/server/connection/identify",
            &[RequestType::Post],
            Transports::WebsocketOnly,
            handler(connection_identify),
        );
        r.register("/server/websocket/id", &[RequestType::Get], Transports::WebsocketOnly, handler(websocket_id));
        r.register("/server/logs/rollover", &[RequestType::Post], Transports::All, handler(logs_rollover));
        r.register("/server/restart", &[RequestType::Post], Transports::All, handler(server_restart));
    }
}

/// The end of a "Closed" log line: who the client was and how long it stayed.
pub fn describe_close(name: Option<String>, opened: std::time::Instant) -> String {
    let secs = opened.elapsed().as_secs();
    let open_for = match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {}s", secs / 60, secs % 60),
        _ => format!("{}h {}m", secs / 3600, secs % 3600 / 60),
    };
    format!("Name: {}, Open For: {open_for}", name.as_deref().unwrap_or("(not identified)"))
}

fn rpc_error(code: i64, message: &str, id: Value) -> Value {
    json!({"jsonrpc": "2.0", "error": {"code": code, "message": message}, "id": id})
}

/// Turns internal events into the notifications Moonraker sends for them.
async fn forward_notifications(app: Arc<App>) {
    let mut rx = app.events.subscribe();
    loop {
        match rx.recv().await {
            Ok(Event::KlippyReady) => app.notify("klippy_ready", vec![]),
            Ok(Event::KlippyShutdown) => app.notify("klippy_shutdown", vec![]),
            Ok(Event::KlippyDisconnected) => app.notify("klippy_disconnected", vec![]),
            Ok(Event::GcodeResponse(line)) => app.notify("gcode_response", vec![json!(line)]),
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(n)) => tracing::warn!("notifications fell behind by {n} events"),
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

async fn server_info(app: Arc<App>, req: Request) -> ApiResult {
    let raw = req.args.opt_bool("raw")?.unwrap_or(false);
    let mut warnings: Vec<String> = app.warnings.lock().expect("warnings lock").clone();
    warnings.extend(app.agent_warnings.lock().expect("agent warnings lock").values().flatten().cloned());
    warnings.extend(app.version_warnings.lock().expect("version warnings lock").values().cloned());
    warnings
        .extend(app.actions.agent_warnings(&app.registry.read().expect("registry lock"), |a| {
            crate::extensions::is_connected(&app, a)
        }));
    let warnings: Vec<String> = warnings.into_iter().map(|w| if raw { w } else { w.replace('\n', "<br/>") }).collect();
    let state = app.klippy.state();
    Ok(json!({
        "klippy_connected": app.klippy.is_connected(),
        "klippy_state": state.0.as_str(),
        "components": COMPONENTS
            .iter()
            .copied()
            .chain(app.octoprint.as_ref().map(|_| "octoprint_compat"))
            .chain(app.avahi.as_ref().map(|_| "zeroconf"))
            .chain(crate::files::analysis::is_active(&app).then_some("analysis"))
            .chain(app.agents.components())
            .collect::<Vec<_>>(),
        "failed_components": [],
        "registered_directories": app.files.root_names(),
        "warnings": warnings,
        "websocket_count": app.client_count(),
        "moonraker_version": app.compat.moonraker_version(req.conn.and_then(|c| app.client_name(c)).as_deref()),
        "missing_klippy_requirements": app.klippy.missing_requirements(),
        "api_version": API_VERSION,
        "api_version_string": API_VERSION.map(|v| v.to_string()).join("."),
        "capabilities": crate::capabilities::capabilities(&app),
    }))
}

async fn server_config(app: Arc<App>, _req: Request) -> ApiResult {
    Ok(json!({"config": app.config.parsed(), "orig": app.config.orig(), "files": app.config.files()}))
}

/// Restarts orrery, as Moonraker's `server.restart`: it answers first, then shuts down as for
/// SIGTERM and starts its program again in the same process.
async fn server_restart(app: Arc<App>, _req: Request) -> ApiResult {
    tokio::spawn(async move {
        // Time for the answer to reach the client before the connections close.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        app.restart.notify_one();
    });
    Ok(json!("ok"))
}

/// Starts a new log file for orrery, Klipper, or both. Klipper's needs Klipper stopped; see
/// [`crate::services::rollover_klipper_log`].
async fn logs_rollover(app: Arc<App>, req: Request) -> ApiResult {
    let mut apps = vec!["moonraker", "klipper"];
    if let Some(app) = req.args.opt_str("application")? {
        if !apps.contains(&app.as_str()) {
            return Err(ApiError::bad_request(format!("Unknown application {app}")));
        }
        apps.retain(|a| *a == app);
    }
    let (mut rolled_over, mut failed) = (Vec::new(), Map::new());
    if apps.contains(&"moonraker") {
        match tokio::task::spawn_blocking(crate::logfile::rollover).await {
            Ok(Some(Ok(()))) => {
                tracing::info!("Started a new log file");
                rolled_over.push("moonraker");
            }
            Ok(Some(Err(e))) => drop(failed.insert("moonraker".into(), json!(e.to_string()))),
            Ok(None) => drop(failed.insert("moonraker".into(), json!("File Logging Disabled"))),
            Err(e) => drop(failed.insert("moonraker".into(), json!(e.to_string()))),
        }
    }
    if apps.contains(&"klipper") {
        match crate::services::rollover_klipper_log(&app).await {
            Ok(()) => rolled_over.push("klipper"),
            Err(e) => drop(failed.insert("klipper".into(), json!(e))),
        }
    }
    Ok(json!({"rolled_over": rolled_over, "failed": failed}))
}

const CLIENT_TYPES: &[&str] = &["web", "mobile", "desktop", "display", "bot", "agent", "other"];

async fn connection_identify(app: Arc<App>, req: Request) -> ApiResult {
    let conn = req.conn.ok_or_else(|| ApiError::bad_request("No connection associated with request"))?;
    let name = req.args.str("client_name")?;
    let version = req.args.str("version")?;
    let client_type = req.args.str("type")?.to_ascii_lowercase();
    let url = req.args.str("url")?;
    if !CLIENT_TYPES.contains(&client_type.as_str()) {
        return Err(ApiError::bad_request(format!("Invalid Client Type: {client_type}")));
    }
    // A key sent here gives the connection the key's rights, as Moonraker's `authenticate`.
    // Applied before `access_token` so a simultaneous user login isn't overwritten.
    if let Some(key) = req.args.opt_str("api_key")?.filter(|k| !k.trim().is_empty()) {
        match app.keys.lookup(key.trim()) {
            Some(access) => {
                app.set_client_access(conn, access);
                tracing::info!(target: "orrery::auth", "Connection {conn} identified with a key: {}", app.client_access(conn).requester());
            }
            None => {
                let e = ApiError::new(401, "Invalid API Key");
                app.auth.log_refusal(&req.access, "server.connection.identify", &e);
                return Err(e);
            }
        }
    }
    // A token sent here logs the connection in as its user, as Moonraker's `authenticate`.
    if let Some(token) = req.args.opt_str("access_token")?.filter(|t| !t.trim().is_empty()) {
        let checked = app.users.check_token(token.trim(), crate::users::TokenType::Access, true);
        let role = checked.and_then(|name| app.users.role_of(&name).map(|role| (name, role)));
        match role {
            Ok((name, role)) => {
                app.set_client_user(conn, &name, role);
                tracing::info!(target: "orrery::auth", "Connection {conn} identified as user {name}: {}", app.client_access(conn).requester());
            }
            Err(e) => {
                app.auth.log_refusal(&req.access, "server.connection.identify", &e);
                return Err(ApiError::new(401, e.message));
            }
        }
    }
    // As in Moonraker, a websocket with no rights can't identify without a token or key. That
    // 401 is what makes Fluidd show its login screen. The unix socket's agents claim their
    // rights after identifying, so it's left out.
    if !app.client_peer(conn).unix && app.client_access(conn).role.is_none() {
        let e = ApiError::new(401, "Unauthorized");
        app.auth.log_refusal(&req.access, "server.connection.identify", &e);
        return Err(e);
    }
    let identity = json!({"name": name, "version": version, "type": client_type, "url": url});
    {
        let mut clients = app.clients.lock().expect("clients lock");
        let client = clients.get_mut(&conn).ok_or_else(|| ApiError::bad_request("Connection closed"))?;
        if client.identity.is_some() {
            return Err(ApiError::bad_request(format!("Connection already identified: {conn}")));
        }
        client.identity = Some(identity.clone());
    }
    if client_type == "agent"
        && let Err(e) = crate::extensions::register_agent(&app, conn, &name, &identity).await
    {
        // As in Moonraker, the connection stays identified, but not as an agent.
        if let Some(c) = app.clients.lock().expect("clients lock").get_mut(&conn) {
            c.identity.as_mut().expect("identified above")["type"] = json!("");
        }
        return Err(e);
    }
    let transport = if app.client_peer(conn).unix { "Unix Socket" } else { "Websocket" };
    // An agent logs "Agent X connected" instead.
    if client_type == "agent" {
        tracing::debug!("{transport} {conn} Client Identified - Name: {name}, Version: {version}, Type: {client_type}");
    } else {
        tracing::info!("{transport} {conn} Client Identified - Name: {name}, Version: {version}, Type: {client_type}");
    }
    Ok(json!({"connection_id": conn}))
}

async fn websocket_id(_app: Arc<App>, req: Request) -> ApiResult {
    let conn = req.conn.ok_or_else(|| ApiError::bad_request("No connection associated with request"))?;
    Ok(json!({"websocket_id": conn}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn connection_identify_preserves_user_with_api_key_and_trims_key() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("moonraker.conf"),
            log_file: None,
            database: None,
        };
        let mut config = Config::parse("[server]\n").unwrap();
        config
            .parse_toml(
                "[authorization.users]\nadmin = [\"alice\"]\n[authorization.keys]\nviewer = [\"dash\"]\n",
                Path::new("orrery.toml"),
            )
            .unwrap();
        let app = App::new(config, paths).unwrap();
        let user: crate::users::User =
            serde_json::from_value(json!({"username": "alice", "source": "local", "created_on": 0.0})).unwrap();
        app.users.store(&app.database, user).unwrap();
        let access_token = app.users.log_in(&app.database, "alice").unwrap().token;
        let api_key = app.keys.get("dash").unwrap();

        let (tx, _rx) = mpsc::channel(4);
        let conn = app.add_client(tx, Peer::default(), Access::none("test"));
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "server.connection.identify",
            "params": {
                "client_name": "fluidd",
                "version": "1.0",
                "type": "web",
                "url": "",
                "access_token": access_token,
                "api_key": format!("  {api_key}  "),
            },
            "id": 1,
        })
        .to_string();
        let reply: Value = serde_json::from_str(&app.dispatch_jsonrpc(&msg, Some(conn)).await.unwrap()).unwrap();
        assert!(reply.get("result").is_some(), "{reply}");
        let access = app.client_access(conn);
        assert_eq!(access.user.as_deref(), Some("alice"));
        assert_eq!(access.role, Some(crate::auth::Role::Admin));
        assert_eq!(access.key.as_deref(), Some("dash"));
    }

    #[test]
    fn bounded_client_queue_drops_when_full_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("moonraker.conf"),
            log_file: None,
            database: None,
        };
        let app = App::new(Config::parse("[server]\n").unwrap(), paths).unwrap();
        let (tx, mut rx) = mpsc::channel(2);
        let conn = app.add_client(tx, Peer::default(), Access::default());

        for i in 0..5 {
            app.notify("gcode_response", vec![json!(format!("line {i}"))]);
        }
        assert_eq!(app.client_access(conn).role, None);
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
    }
}
