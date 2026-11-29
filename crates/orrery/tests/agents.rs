//! Agents: programs that connect to Orrery and add to its API, started by Orrery or not
//! (docs/configuration/agents.md).

use std::time::{Duration, Instant};

use orrery_testkit::client::Outcome;
use orrery_testkit::{Orrery, Transport, assert_error, assert_includes};
use serde_json::{Value, json};

/// How long a notification or a relayed call may take.
const WAIT: Duration = Duration::from_secs(3);

/// The params of a test agent's `server.connection.identify`.
fn identify(name: &str) -> Value {
    json!({"client_name": name, "version": "0.1", "type": "agent", "url": "https://example.invalid"})
}

/// The transport a test agent uses for a test on `transport`: the same one, but the websocket
/// for HTTP.
fn agent_transport(transport: Transport) -> Transport {
    if transport == Transport::Http { Transport::Ws } else { transport }
}

/// Calls `call` until it returns the error `code`, for up to `within`. For what Orrery does a
/// moment later, such as noticing that an agent disconnected.
async fn until_error<F: Future<Output = Outcome>>(call: impl Fn() -> F, code: i64, within: Duration) {
    let deadline = Instant::now() + within;
    loop {
        let outcome = call().await;
        if matches!(&outcome, Err(e) if e.code == code) || Instant::now() > deadline {
            assert_error(&outcome, code, None);
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn object(value: Value) -> serde_json::Map<String, Value> {
    let Value::Object(map) = value else { panic!("{value} isn't an object") };
    map
}

/// A server in `[spoolman]` turns on the built-in Spoolman agent. With no `[agent.spoolman]`
/// table, a `[spoolman]` server gives the agent Moonraker's names. `command = false` keeps
/// Orrery from starting orrery-spoolman, so the test agent stands in for it.
#[tokio::test]
async fn a_server_in_spoolman_turns_on_the_builtin_spoolman_agent() {
    // A call to an agent that isn't there yet waits up to 10 s, in case it's still starting
    // (agent-start-wait in docs/known-issues.md), so the transports run at once.
    async fn run(transport: Transport) {
        let orrery = Orrery::new()
            .moonraker_conf("[spoolman]\nserver: http://spoolman.invalid:7912\n")
            .orrery_toml("[agent.spoolman]\ncommand = false\n")
            .start()
            .await;
        let client = orrery.client(transport).await;
        assert_includes(
            &client.call_ok("server.info", json!(null)).await,
            json!({"components": {"$contains": ["spoolman"]}, "warnings": []}),
        );
        // Fluidd connects to Spoolman itself, at the server listed here.
        assert_includes(
            &client.call_ok("server.config", json!(null)).await,
            json!({"config": {"spoolman": {"$exact": true, "server": "http://spoolman.invalid:7912", "sync_rate": 5}}}),
        );
        let spool_id =
            || client.call_at("server.spoolman.get_spool_id", json!(null), "GET", "/server/spoolman/spool_id");
        assert_error(&spool_id().await, 400, Some("Agent spoolman not connected"));

        let agent = orrery.agent("spoolman", json!({"get_spool_id": {"result": {"spool_id": 3}}})).await;
        let endpoint = json!({"path": "spool_id", "request_methods": ["GET", "POST"]});
        assert_eq!(agent.call_ok("orrery.agent.register_endpoint", Some(endpoint)).await, json!("ok"));
        assert_includes(&spool_id().await.unwrap(), json!({"spool_id": 3}));
    }
    tokio::join!(run(Transport::Ws), run(Transport::Http));
}

/// An `[update_manager]` section turns on the built-in update manager agent. With
/// `[update_manager]` in moonraker.conf, the fallback, the agent gets Moonraker's
/// machine.update.* names and notifications. `command = false` keeps Orrery from starting
/// orrery-updater, so the test agent stands in for it.
#[tokio::test]
async fn an_update_manager_section_turns_on_the_builtin_update_manager_agent() {
    // A call to an agent that isn't there yet waits up to 10 s, in case it's still starting
    // (agent-start-wait in docs/known-issues.md), so the transports run at once.
    async fn run(transport: Transport) {
        let orrery = Orrery::new()
        .moonraker_conf(
            "[update_manager]\nrefresh_interval: 168\n\n[update_manager crowsnest]\ntype: git_repo\npath: ~/crowsnest\n",
        )
        .orrery_toml("[agent.update_manager]\ncommand = false\n\n[update_manager.printerkeep]\ntype = \"executable\"\n")
        .start()
        .await;
        let ws = orrery.ws().await;
        let client = orrery.client(transport).await;
        assert_includes(
            &client.call_ok("server.info", json!(null)).await,
            json!({"components": {"$contains": ["update_manager"]}, "warnings": []}),
        );
        let status = || client.call_at("machine.update.status", json!(null), "GET", "/machine/update/status");
        assert_error(&status().await, 400, Some("Agent update_manager not connected"));

        let agent =
            orrery.agent("update_manager", json!({"status": {"result": {"busy": false, "version_info": {}}}})).await;
        let endpoint = json!({"path": "status", "request_methods": ["GET"]});
        assert_eq!(agent.call_ok("orrery.agent.register_endpoint", Some(endpoint)).await, json!("ok"));
        assert_includes(&status().await.unwrap(), json!({"busy": false, "version_info": {}}));
        // The agent finds its entries in both files.
        assert_includes(
            &agent.call_ok("orrery.agent.config", None).await,
            json!({"section": "update_manager", "options": {"refresh_interval": "168"}, "named": ["crowsnest", "printerkeep"]}),
        );
        let event = json!({"event": "update_refreshed", "data": {"busy": false, "version_info": {}}});
        assert_eq!(agent.call_ok("connection.send_event", Some(event)).await, json!("ok"));
        ws.expect_notification("notify_update_refreshed", json!([{"busy": false}]), WAIT).await;
    }
    tokio::join!(run(Transport::Ws), run(Transport::Http));
}

/// call_roles gives some of an agent's methods their own role. The agent's call_role is admin,
/// and call_roles lets viewers call its status method. A mapped name gets the role of the
/// agent method it reaches.
#[tokio::test]
async fn call_roles_gives_some_of_an_agents_methods_their_own_role() {
    let orrery = Orrery::new()
        .orrery_toml(
            r#"
[authorization.keys]
viewer = ["dashboard"]

[agent.update]
call_role = "admin"

[agent.update.maps]
"machine.update" = "agent.update"

[agent.update.call_roles]
status = "viewer"
"#,
        )
        .start()
        .await;
    let http = orrery.http();
    let viewer = http.get("/orrery/access/key/get").query("name=dashboard").send().await.unwrap();
    let viewer = viewer["key"].as_str().unwrap().to_owned();
    let agent = orrery
        .agent("update", json!({"status": {"result": {"busy": false}}, "refresh": {"result": {"busy": true}}}))
        .await;
    for (path, verb) in [("status", "GET"), ("refresh", "POST")] {
        let endpoint = json!({"path": path, "request_methods": [verb]});
        agent.call_ok("orrery.agent.register_endpoint", Some(endpoint)).await;
    }

    // The viewer may call status, by its mapped name and by the agent's own.
    for path in ["/machine/update/status", "/agent/update/status"] {
        let status = http.get(path).header("X-Api-Key", &viewer).send().await;
        assert_includes(&status.unwrap(), json!({"busy": false}));
    }
    // The rest needs the agent's call_role.
    assert_error(
        &http.post("/machine/update/refresh").header("X-Api-Key", &viewer).send().await,
        403,
        Some(
            "Only an admin can call refresh on the agent update. This connection has the viewer role, from its \
             API key, so it can watch the printer but can't control it.",
        ),
    );
    assert_includes(&http.post("/machine/update/refresh").send().await.unwrap(), json!({"busy": true}));
}

/// Only the process Orrery started can claim the name of an agent with a command. The agent is
/// `sleep`, which never connects, so the test tries its name.
#[tokio::test]
async fn only_the_process_orrery_started_can_claim_the_name_of_an_agent_with_a_command() {
    let orrery = Orrery::new().orrery_toml("[agent.sleeper]\ncommand = [\"sleep\", \"60\"]\n").start().await;
    let unix = orrery.client(Transport::Unix).await;
    assert_error(
        &unix.call("server.connection.identify", identify("sleeper")).await,
        400,
        Some("Agent 'sleeper' is one orrery starts, so it must connect from the process orrery started"),
    );
    assert_includes(&unix.call_ok("server.extensions.list", json!(null)).await, json!({"agents": []}));
}

/// Only the unix socket, and the configured user, can claim a configured agent's name.
#[tokio::test]
async fn only_the_unix_socket_and_the_configured_user_can_claim_a_configured_agents_name() {
    for transport in [Transport::Ws, Transport::Unix] {
        let orrery = Orrery::new().orrery_toml("[agent.spoolman]\nuser = 0\n").start().await;
        let client = orrery.client(transport).await;
        let message = match transport {
            Transport::Ws => {
                "Agent 'spoolman' is configured in orrery.toml, so it must connect over the unix socket, or send its key"
            }
            _ => "Agent 'spoolman' must connect as user 0",
        };
        assert_error(&client.call("server.connection.identify", identify("spoolman")).await, 400, Some(message));
        assert_includes(&client.call_ok("server.extensions.list", json!(null)).await, json!({"agents": []}));
    }
}

/// Orrery starts the agents with a command, and starts them again when they exit. The agent is
/// a small Python program in the data folder.
#[tokio::test]
async fn orrery_starts_the_agents_with_a_command_and_starts_them_again_when_they_exit() {
    const AGENT: &str = r#"import json, os, socket, sys

# Counts its starts in a file, so a restart shows.
with open("starts.txt", "a") as f:
    f.write("x")
with open("starts.txt") as f:
    starts = len(f.read())
print(f"started {starts} times", flush=True)

sock = socket.socket(socket.AF_UNIX)
sock.connect(os.environ["ORRERY_SOCKET"])

def send(msg):
    sock.sendall(json.dumps(msg).encode() + b"\x03")

send({"jsonrpc": "2.0", "method": "server.connection.identify", "id": 1, "params": {
    "client_name": os.environ["ORRERY_AGENT"], "version": "1", "type": "agent", "url": ""}})
buf = b""
while True:
    data = sock.recv(65536)
    if not data:
        sys.exit(0)
    buf += data
    while b"\x03" in buf:
        raw, buf = buf.split(b"\x03", 1)
        msg = json.loads(raw)
        if "id" not in msg or "method" not in msg:
            continue
        if msg["method"] == "starts":
            send({"jsonrpc": "2.0", "result": {"starts": starts, "cwd_has_config": os.path.isdir("config")}, "id": msg["id"]})
        elif msg["method"] == "quit":
            send({"jsonrpc": "2.0", "result": "bye", "id": msg["id"]})
            sys.exit(3)
"#;
    for transport in [Transport::Ws, Transport::Http] {
        let orrery = Orrery::new()
            .orrery_toml(
                "[agent.started]\ncommand = [\"python3\", \"-I\", \"agent.py\"]\n\n[agent.missing]\ncommand = \"/nonexistent/orrery-agent\"\n",
            )
            .file("agent.py", AGENT)
            .start()
            .await;
        let client = orrery.client(transport).await;
        let started = json!({"agents": [{"name": "started", "type": "agent"}]});
        client.call_until("server.extensions.list", json!(null), started, Duration::from_secs(5)).await;
        // It runs in the data folder.
        let starts = json!({"agent": "started", "method": "starts"});
        assert_includes(
            &client.call_ok("server.extensions.request", starts.clone()).await,
            json!({"starts": 1, "cwd_has_config": true}),
        );
        assert_includes(
            &client.call_ok("server.info", json!(null)).await,
            json!({"warnings": {"$contains": ["$regex:^orrery can't start the agent missing: /nonexistent/orrery-agent: "]}}),
        );
        // The agent exits; Orrery starts it again a second later.
        let quit = json!({"agent": "started", "method": "quit"});
        assert_eq!(client.call_ok("server.extensions.request", quit).await, json!("bye"));
        client.call_until("server.extensions.request", starts, json!({"starts": 2}), Duration::from_secs(5)).await;
    }
}

/// An agent reads its own config section. orrery.toml's values keep their types and win;
/// moonraker.conf's are text.
#[tokio::test]
async fn an_agent_reads_its_own_config_section() {
    for transport in [Transport::Ws, Transport::Unix] {
        let orrery = Orrery::new()
            .moonraker_conf("[test-agent]\nserver: http://old.invalid\ntimeout: 5\n\n[test-agent front]\npath: ~/front\n")
            .orrery_toml(
                "[test-agent]\nserver = \"http://spoolman.invalid:7912\"\nsync_rate = 5\n\n[test-agent.back]\npath = \"~/back\"\n",
            )
            .start()
            .await;
        let agent = orrery.agent_via(transport, "test-agent", json!({})).await;
        let config = |section: Option<&str>| agent.call("orrery.agent.config", section.map(|s| json!({"section": s})));
        assert_includes(
            &config(None).await.unwrap().unwrap(),
            json!({
                "section": "test-agent",
                "exists": true,
                "options": {"$exact": true, "server": "http://spoolman.invalid:7912", "timeout": "5", "sync_rate": 5},
                // The options orrery.toml sets, for options an agent takes only from there.
                "from_orrery_toml": ["server", "sync_rate"],
                // Its named sections, from both files.
                "named": ["front", "back"],
            }),
        );
        assert_includes(
            &config(Some("test-agent front")).await.unwrap().unwrap(),
            json!({"exists": true, "options": {"$exact": true, "path": "~/front"}, "from_orrery_toml": [], "named": []}),
        );
        assert_includes(
            &config(Some("test-agent extra")).await.unwrap().unwrap(),
            json!({"exists": false, "options": {}}),
        );
        assert_error(
            &config(Some("server")).await.unwrap(),
            400,
            Some("Agent test-agent may not read the section [server]"),
        );
    }
}

/// An agent registers endpoints under its own prefix. Any agent can do this, configured in
/// orrery.toml or not.
#[tokio::test]
async fn an_agent_registers_endpoints_under_its_own_prefix() {
    for transport in [Transport::Ws, Transport::Http, Transport::Unix] {
        let orrery = Orrery::new().start().await;
        let client = orrery.client(transport).await;
        let agent = orrery
            .agent_via(
                agent_transport(transport),
                "test-agent",
                json!({
                    "get_spool_id": {"result": {"spool_id": 3}},
                    "post_spool_id": {"result": {"spool_id": 5}},
                    "proxy": {"error": {"code": 503, "message": "Spoolman server not available"}},
                    "status": {"error": {"code": -32602, "message": "bad params"}},
                }),
            )
            .await;
        let register = |path: &str, methods: Value| {
            agent.call("orrery.agent.register_endpoint", Some(json!({"path": path, "request_methods": methods})))
        };
        assert_eq!(register("spool_id", json!(["GET", "POST"])).await.unwrap().unwrap(), json!("ok"));
        let get = client.call_at("agent.test-agent.get_spool_id", json!(null), "GET", "/agent/test-agent/spool_id");
        assert_includes(&get.await.unwrap(), json!({"spool_id": 3}));
        agent.expect_notification("get_spool_id", json!(null), WAIT).await;
        let post = client.call_at(
            "agent.test-agent.post_spool_id",
            json!({"spool_id": 5}),
            "POST",
            "/agent/test-agent/spool_id",
        );
        assert_includes(&post.await.unwrap(), json!({"spool_id": 5}));
        agent.expect_notification("post_spool_id", json!({"spool_id": 5}), WAIT).await;

        // The agent's error code is the endpoint's status, as a built-in endpoint's would be. A
        // code that isn't an HTTP status becomes a 500, with the agent's error as data.
        assert_eq!(register("proxy", json!(["POST"])).await.unwrap().unwrap(), json!("ok"));
        assert_error(
            &client.call_at("agent.test-agent.proxy", json!(null), "POST", "/agent/test-agent/proxy").await,
            503,
            Some("Spoolman server not available"),
        );
        assert_eq!(register("status", json!(["GET"])).await.unwrap().unwrap(), json!("ok"));
        let status = client.call_at("agent.test-agent.status", json!(null), "GET", "/agent/test-agent/status").await;
        assert_error(&status, 500, Some("bad params"));
        if transport != Transport::Http {
            assert_eq!(status.unwrap_err().data, Some(json!({"code": -32602, "message": "bad params"})));
        }
        assert_error(
            &register("spool_id", json!(["GET"])).await.unwrap(),
            400,
            Some("Endpoint /agent/test-agent/spool_id already registered"),
        );
        let outside = register("../server", json!(["GET"])).await.unwrap();
        assert_error(&outside, 400, None);
        assert!(outside.unwrap_err().message.starts_with("Invalid endpoint path"));
        if transport != Transport::Http {
            let other = json!({"path": "other", "request_methods": ["GET"]});
            assert_error(
                &client.call("orrery.agent.register_endpoint", other).await,
                400,
                Some("Only connections of the 'agent' type can use orrery.agent methods"),
            );
        }

        // The endpoints go away with the agent.
        drop(agent);
        let code = if transport == Transport::Http { 404 } else { -32601 };
        let gone = || client.call_at("agent.test-agent.get_spool_id", json!(null), "GET", "/agent/test-agent/spool_id");
        until_error(gone, code, Duration::from_secs(2)).await;
    }
}

/// An agent adds a field to the job history records.
#[tokio::test]
async fn an_agent_adds_a_field_to_the_job_history_records() {
    let orrery = Orrery::new()
        .file("gcodes/cube.gcode", "G28\n")
        .orrery_toml("[agent.spoolman]\nhistory_fields = [\"spool_ids\"]\n")
        .klippy("ready")
        .start()
        .await;
    let ws = orrery.client(Transport::Ws).await;
    let agent = orrery.agent("spoolman", json!({})).await;
    let field = |params: Value| agent.call("orrery.agent.history_field", Some(params));
    assert_error(
        &field(json!({"name": "spool_ids", "value": [3]})).await.unwrap(),
        400,
        Some("No print job is being recorded"),
    );
    orrery.klippy().update_objects(&object(json!({"print_stats": {"state": "printing", "filename": "cube.gcode"}})));
    ws.rpc().expect_notification("notify_history_changed", json!([{"action": "added"}]), WAIT).await;
    let set = field(json!({"name": "spool_ids", "value": [3], "description": "Spool IDs used"})).await;
    assert_eq!(set.unwrap().unwrap(), json!("ok"));
    let other = field(json!({"name": "weight", "value": 12})).await.unwrap();
    assert_error(&other, 400, None);
    assert!(other.unwrap_err().message.contains("may not set the history field weight"));

    ws.call_ok("printer.print.cancel", json!(null)).await;
    let aux = json!([{"provider": "spoolman", "name": "spool_ids", "value": [3], "description": "Spool IDs used", "units": null}]);
    ws.rpc()
        .expect_notification(
            "notify_history_changed",
            json!([{"action": "finished", "job": {"status": "cancelled", "auxiliary_data": aux}}]),
            WAIT,
        )
        .await;
    assert_includes(&ws.call_ok("server.history.list", json!(null)).await, json!({"jobs": [{"auxiliary_data": aux}]}));
}

/// orrery.toml gives an agent Moonraker's built-in names. With the maps below, Fluidd's Spoolman
/// calls (server.spoolman.*, and /server/spoolman/* over HTTP) reach the agent, and the agent's
/// events go out as Moonraker's Spoolman notifications.
#[tokio::test]
async fn orrery_toml_gives_an_agent_moonrakers_builtin_names() {
    // A call to an agent that isn't there yet waits up to 10 s, in case it's still starting
    // (agent-start-wait in docs/known-issues.md), so the transports run at once.
    async fn run(transport: Transport) {
        let orrery = Orrery::new()
            .orrery_toml(
                r#"
[agent.spoolman]
component = "spoolman"

[agent.spoolman.maps]
"server.spoolman" = "agent.spoolman"
"notify_active_spool_set" = "agent.spoolman.active_spool_set"
"#,
            )
            .start()
            .await;
        let ws = orrery.ws().await;
        let client = orrery.client(transport).await;
        assert_includes(
            &client.call_ok("server.info", json!(null)).await,
            json!({"components": {"$contains": ["spoolman", "extensions"]}}),
        );
        // Mapped names answer before the agent connects.
        let spool_id =
            || client.call_at("server.spoolman.get_spool_id", json!(null), "GET", "/server/spoolman/spool_id");
        assert_error(&spool_id().await, 400, Some("Agent spoolman not connected"));

        let agent = orrery
            .agent(
                "spoolman",
                json!({"get_spool_id": {"result": {"spool_id": 3}}, "proxy": {"result": {"name": "PLA"}}}),
            )
            .await;
        for (path, methods) in [("spool_id", json!(["GET", "POST"])), ("proxy", json!(["POST"]))] {
            let endpoint = json!({"path": path, "request_methods": methods});
            agent.call_ok("orrery.agent.register_endpoint", Some(endpoint)).await;
        }
        assert_includes(&spool_id().await.unwrap(), json!({"spool_id": 3}));
        let proxy = json!({"request_method": "GET", "path": "/v1/spool/3"});
        let answer = client.call_at("server.spoolman.proxy", proxy.clone(), "POST", "/server/spoolman/proxy").await;
        assert_includes(&answer.unwrap(), json!({"name": "PLA"}));
        agent.expect_notification("proxy", proxy, WAIT).await;
        // A mapped name the agent didn't register is simply missing.
        let code = if transport == Transport::Http { 404 } else { -32601 };
        assert_error(
            &client.call_at("server.spoolman.status", json!(null), "GET", "/server/spoolman/status").await,
            code,
            None,
        );

        let event = json!({"event": "active_spool_set", "data": {"spool_id": 3}});
        assert_eq!(agent.call_ok("connection.send_event", Some(event)).await, json!("ok"));
        ws.expect_notification("notify_active_spool_set", json!([{"spool_id": 3}]), WAIT).await;
        agent.call_ok("connection.send_event", Some(json!({"event": "something_else"}))).await;
        ws.expect_notification("notify_agent_event", json!([{"agent": "spoolman", "event": "something_else"}]), WAIT)
            .await;
    }
    tokio::join!(run(Transport::Ws), run(Transport::Http), run(Transport::Unix));
}

/// An agent lists its own warnings in server.info. orrery.agent.set_warnings replaces the
/// agent's warnings, and they go away when it disconnects.
#[tokio::test]
async fn an_agent_lists_its_own_warnings_in_server_info() {
    let orrery = Orrery::new().start().await;
    let ws = orrery.client(Transport::Ws).await;
    assert_includes(&ws.call_ok("server.info", json!(null)).await, json!({"warnings": []}));
    let agent = orrery.agent("test-agent", json!({})).await;
    let set = |warnings: Value| agent.call("orrery.agent.set_warnings", Some(json!({"warnings": warnings})));

    let both = json!(["[test-agent front]: type web isn't supported yet", "second"]);
    assert_eq!(set(both.clone()).await.unwrap().unwrap(), json!("ok"));
    assert_includes(&ws.call_ok("server.info", json!(null)).await, json!({"warnings": both}));
    assert_eq!(set(json!(["second"])).await.unwrap().unwrap(), json!("ok"));
    assert_includes(&ws.call_ok("server.info", json!(null)).await, json!({"warnings": ["second"]}));
    assert_error(&set(json!("second")).await.unwrap(), 400, Some("warnings must be a list of strings"));

    // Orrery notices the closed connection a moment later.
    drop(agent);
    ws.call_until("server.info", json!(null), json!({"warnings": []}), Duration::from_secs(2)).await;
}
