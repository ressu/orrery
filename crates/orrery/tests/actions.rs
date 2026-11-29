//! Actions: named things to do, run by clients, Klipper's macros, and buttons
//! (docs/design/2026-11-23-buttons-and-actions.md).

use std::time::Duration;

use orrery_testkit::{Orrery, Transport, assert_error, assert_includes};
use serde_json::json;

/// How long a notification, a relayed call, or a request to Klippy may take.
const WAIT: Duration = Duration::from_secs(3);

/// Actions run for clients and Klipper's macros, with the caller's role. The client is an
/// operator. An action's role decides who may run it, and each call is checked as if the
/// caller sent it.
#[tokio::test]
async fn actions_run_for_clients_and_klippers_macros_with_the_callers_role() {
    let orrery = Orrery::new()
        .orrery_toml(
            r#"
[authorization.networks]
operator = ["127.0.0.0/8"]

[action.hello]
gcode = "ECHO_hello"

[action.say]
method = "printer.gcode.script"

[action.fixed]
method = "printer.gcode.script"
params = { script = "ECHO_fixed" }

[action.admins_only]
gcode = "ECHO_admin"
role = "admin"

[action.nothing]
method = "server.nothing"
"#,
        )
        .klippy("ready")
        .start()
        .await;
    let ws = orrery.client(Transport::Ws).await;
    assert_includes(
        &ws.call_ok("server.info", json!(null)).await,
        json!({"warnings": {"$contains": ["[action.nothing]: Orrery has no method server.nothing, so the action is left out"]}}),
    );
    assert_eq!(ws.call_ok("server.actions.run", json!({"action": "hello"})).await, json!("ok"));
    ws.rpc().expect_notification("notify_gcode_response", json!(["// hello"]), WAIT).await;
    // The caller's arguments go to the method; the full name works too.
    assert_eq!(
        ws.call_ok("server.actions.run", json!({"action": "action.say", "script": "ECHO_said"})).await,
        json!("ok")
    );
    ws.rpc().expect_notification("notify_gcode_response", json!(["// said"]), WAIT).await;

    let run = |params| ws.call("server.actions.run", params);
    assert_error(
        &run(json!({"action": "fixed", "script": "ECHO_other"})).await,
        400,
        Some("The action fixed sets script itself"),
    );
    assert_error(
        &run(json!({"action": "hello", "script": "ECHO_other"})).await,
        400,
        Some("The action hello runs gcode, and takes no arguments"),
    );
    assert_error(
        &run(json!({"action": "admins_only"})).await,
        403,
        Some(
            "Only an admin can run the action admins_only. This connection has the operator role, from its \
             network, so it can print but can't change the printer's setup.",
        ),
    );
    // The built-in shutdown is the operator's to run, but machine.shutdown needs admin.
    assert_error(
        &run(json!({"action": "shutdown"})).await,
        403,
        Some(
            "Only an admin can shut down the printer's computer. This connection has the operator role, from its \
             network, so it can print but can't change the printer's setup.",
        ),
    );
    assert_error(&run(json!({"action": "nothing"})).await, 400, Some("No action nothing"));

    // A macro calls `action_call_remote_method("run_action", action="say", script="ECHO_macro")`.
    orrery.klippy().call_remote_method("run_action", json!({"action": "say", "script": "ECHO_macro"})).unwrap();
    orrery.expect_klippy_request(json!({"method": "gcode/script", "params": {"script": "ECHO_macro"}}), WAIT).await;
}

/// Moonraker's remote methods run actions, so macros written for Moonraker keep working.
/// `[moonraker_compat]` registers spoolman_set_active_spool with Klipper while the Spoolman
/// agent is configured. It runs the agent's action set_active_spool, which reaches
/// post_spool_id, and that converts "3" as Moonraker's get_int does. The test agent stands in
/// for orrery-spoolman.
#[tokio::test]
async fn moonrakers_remote_methods_run_actions_so_macros_written_for_moonraker_keep_working() {
    let orrery = Orrery::new()
        .moonraker_conf("[spoolman]\nserver: http://spoolman.invalid:7912\n")
        .orrery_toml("[agent.spoolman]\ncommand = false\n")
        .klippy("ready")
        .start()
        .await;
    let agent = orrery.agent("spoolman", json!({"post_spool_id": {"result": {"spool_id": 3}}})).await;
    let endpoint = json!({"path": "spool_id", "request_methods": ["GET", "POST"]});
    assert_eq!(agent.call_ok("orrery.agent.register_endpoint", Some(endpoint)).await, json!("ok"));

    // A macro: `action_call_remote_method("spoolman_set_active_spool", spool_id=params.ID)`.
    orrery.klippy().call_remote_method("spoolman_set_active_spool", json!({"spool_id": "3"})).unwrap();
    agent.expect_notification("post_spool_id", json!({"spool_id": "3"}), WAIT).await;
    // CLEAR_ACTIVE_SPOOL from Moonraker's docs: `spool_id=None`, which Klipper sends as null.
    // Moonraker passes None to its function, which clears the spool. Orrery leaves the argument
    // out, so the agent gets no params, which post_spool_id takes as no spool; null is refused.
    orrery.klippy().call_remote_method("spoolman_set_active_spool", json!({"spool_id": null})).unwrap();
    agent.expect_notification("post_spool_id", json!(null), WAIT).await;
    // The same through run_action, with the full name.
    let run = json!({"action": "agent.spoolman.action.set_active_spool", "spool_id": 4});
    orrery.klippy().call_remote_method("run_action", run).unwrap();
    agent.expect_notification("post_spool_id", json!({"spool_id": 4}), WAIT).await;

    // The agent can't take Orrery's names.
    let taken = agent
        .call("connection.register_remote_method", Some(json!({"method_name": "spoolman_set_active_spool"})))
        .await
        .unwrap();
    assert_error(&taken, 400, Some("Remote method (spoolman_set_active_spool) already registered"));
}

/// A button turns on the GPIO agent, which reads the buttons as Orrery converted them. pink-0's
/// moonraker.conf button converts to the built-in shutdown action; a template Orrery can't
/// convert is left out with a warning. `command = false` keeps Orrery from starting
/// orrery-gpio, so the test agent stands in for it.
#[tokio::test]
async fn a_button_turns_on_the_gpio_agent_which_reads_the_buttons_as_orrery_converted_them() {
    let orrery = Orrery::new()
        .moonraker_conf(
            r#"
[button SKSM]
pin: !gpio72
on_press:
  {% do call_method("machine.shutdown") %}

[button lights]
pin: gpio5
on_press:
  {% do call_method("printer.gcode.script", script="SET_PIN PIN=lights VALUE=1") %}
on_release:
  {% if event.elapsed_time > 2 %}{% do call_method("machine.reboot") %}{% endif %}
"#,
        )
        .orrery_toml(
            r#"
[agent.gpio]
command = false

[button.power]
pin = "^gpiochip1/gpio23"
on_click = ["lights_on_press"]
on_long_press = ["shutdown", "no_such_action"]
long_press_time = 2.0
"#,
        )
        .start()
        .await;
    let ws = orrery.client(Transport::Ws).await;
    assert_includes(
        &ws.call_ok("server.info", json!(null)).await,
        json!({"warnings": {"$exact": true, "$contains": [
            "Button lights: Orrery converts only a single call_method from moonraker.conf, so on_release is left out; set this button's actions in orrery.toml",
            "[button.power] on_long_press: there's no action no_such_action",
        ]}}),
    );

    let agent = orrery.agent("gpio", json!({})).await;
    let config = |section: &str| agent.call_ok("orrery.agent.config", Some(json!({"section": section})));
    assert_includes(&config("button").await, json!({"exists": true, "named": ["sksm", "lights", "power"]}));
    assert_includes(
        &config("button sksm").await,
        json!({"exists": true, "options": {"$exact": true, "pin": "!gpio72", "on_press": ["shutdown"]}}),
    );
    // Names that don't resolve are left out.
    assert_includes(
        &config("button power").await,
        json!({"options": {
            "$exact": true,
            "pin": "^gpiochip1/gpio23",
            "on_click": ["lights_on_press"],
            "on_long_press": ["shutdown"],
            "long_press_time": 2.0,
        }}),
    );
    let event = json!({"event": "button_event", "data": {"name": "sksm", "event": "press"}});
    assert_eq!(agent.call_ok("connection.send_event", Some(event)).await, json!("ok"));
    ws.rpc().expect_notification("notify_button_event", json!([{"name": "sksm", "event": "press"}]), WAIT).await;
}
