//! Who can do what: roles from networks, keys, users, and proxies in orrery.toml, and how
//! logins, lockouts, and one-shot tokens work (docs/configuration/access.md).

use orrery_testkit::client::{Download, HttpClient};
use orrery_testkit::{Orrery, Transport, assert_error, assert_includes};
use serde_json::{Value, json};

/// The string `field` of a result, such as a key or a token.
fn text(result: &Value, field: &str) -> String {
    result[field].as_str().unwrap_or_else(|| panic!("{field} isn't a string in {result}")).to_owned()
}

/// Downloads a file from `gcodes/`, as the client at `from`, which the trusted proxy names
/// with X-Forwarded-For.
async fn download(http: &HttpClient, path: &str, from: &str) -> Download {
    http.download(path, &[("X-Forwarded-For".into(), from.into())]).await.unwrap()
}

/// An agent's key lets it claim its name over the websocket, with the agent role.
#[tokio::test]
async fn an_agents_key_lets_it_claim_its_name_with_the_agent_role() {
    let orrery = Orrery::new().orrery_toml("[agent.helper]\n[agent.other]\n").start().await;
    let ws = orrery.client(Transport::Ws).await;
    // The test is admin by its network, so it can read the agent's key.
    let key = text(&ws.call_ok("orrery.access.key.get", json!({"name": "agent.helper"})).await, "key");
    let posted =
        ws.call_ok("server.database.post_item", json!({"namespace": "other", "key": "secret", "value": 1})).await;
    assert_includes(&posted, json!({"namespace": "other"}));

    // Identifying with the key gives this connection the agent's permissions, and its name.
    let identify = json!({
        "client_name": "helper",
        "version": "0.1",
        "type": "agent",
        "url": "https://example.invalid",
        "api_key": key,
    });
    assert_includes(
        &ws.call_ok("server.connection.identify", identify).await,
        json!({"connection_id": "$type:number"}),
    );
    assert_includes(&ws.call_ok("server.extensions.list", json!(null)).await, json!({"agents": [{"name": "helper"}]}));
    let own = ws.call_ok("server.database.post_item", json!({"namespace": "helper", "key": "state", "value": 1})).await;
    assert_includes(&own, json!({"namespace": "helper"}));
    let other = ws.call("server.database.get_item", json!({"namespace": "other", "key": "secret"})).await;
    assert_error(&other, 403, None);
    let fluidd =
        ws.call("server.database.post_item", json!({"namespace": "fluidd", "key": "theme", "value": "dark"})).await;
    assert_error(
        &fluidd,
        403,
        Some(
            "Only an operator or admin can change the database namespace fluidd. This connection has the viewer \
             role, from its API key, so it can watch the printer and change only its own agent's data.",
        ),
    );
    assert_error(&ws.call("printer.print.pause", json!(null)).await, 403, None);
}

/// `[moonraker_compat]` can drop the legacy API key and the user source fix.
#[tokio::test]
async fn moonraker_compat_can_drop_the_legacy_api_key_and_the_user_source_fix() {
    for transport in [Transport::Ws, Transport::Http] {
        let orrery = Orrery::new()
            .orrery_toml("[moonraker_compat]\nlegacy_api_key = false\nuser_source_fix = false\n")
            .start()
            .await;
        let client = orrery.client(transport).await;
        assert_error(
            &client.call("access.get_api_key", json!(null)).await,
            400,
            Some("orrery has no Moonraker API key: [moonraker_compat] legacy_api_key is off"),
        );
        assert_includes(
            &client.call_ok("access.info", json!(null)).await,
            json!({"default_source": "local", "available_sources": ["local"]}),
        );
        assert_includes(
            &client.call_ok("access.post_user", json!({"username": "alice", "password": "secret1"})).await,
            json!({"username": "alice", "source": "local"}),
        );
        assert_includes(
            &client.call_ok("access.users.list", json!(null)).await,
            json!({"users": [{"username": "alice", "source": "local"}]}),
        );
        let login = json!({"username": "alice", "password": "secret1", "source": "local"});
        assert_includes(&client.call_ok("access.login", login).await, json!({"username": "alice", "source": "local"}));
        // With Moonraker's name for local users turned off, it isn't a source.
        if transport == Transport::Http {
            let login = json!({"username": "alice", "password": "secret1", "source": "moonraker"});
            assert_error(&client.call("access.login", login).await, 401, Some("orrery has no moonraker login source"));
        }
    }
}

/// With force_logins, networks give no role, but the unix socket keeps its permissions.
#[tokio::test]
async fn with_force_logins_networks_give_no_role_but_the_unix_socket_keeps_its_permissions() {
    for transport in [Transport::Ws, Transport::Http, Transport::Unix] {
        let orrery = Orrery::new()
            .moonraker_conf("[authorization]\nforce_logins: True\ntrusted_clients:\n  127.0.0.0/8\n")
            .start()
            .await;
        let client = orrery.client(transport).await;
        let info = client.call("server.info", json!(null)).await;
        match transport {
            Transport::Ws => assert_error(&info, -32602, Some("Unauthorized")),
            Transport::Http => assert_error(&info, 401, None),
            Transport::Unix => assert_includes(&info.unwrap(), json!({"klippy_connected": false})),
        }
        if transport != Transport::Unix {
            assert_includes(
                &client.call_ok("access.info", json!(null)).await,
                json!({"login_required": true, "trusted": false}),
            );
        }
    }
}

/// Keys declared in orrery.toml, with their roles, rotation, and the Origin check.
#[tokio::test]
async fn keys_from_orrery_toml_have_their_roles_rotate_and_pass_the_origin_check() {
    let orrery = Orrery::new()
        .orrery_toml("[authorization.keys]\nviewer = [\"dashboard\"]\noperator = [\"homeassistant\"]\n")
        .klippy("ready")
        .start()
        .await;
    let http = orrery.http();
    // The test is on a trusted network with admin, so it can read keys.
    let dashboard = http.get("/orrery/access/key/get").query("name=dashboard").send().await.unwrap();
    assert_includes(&dashboard, json!({"name": "dashboard", "key": "$regex:^[0-9a-f]{32}$"}));
    let viewer = text(&dashboard, "key");
    assert_error(&http.get("/orrery/access/key/get").query("name=nobody").send().await, 404, None);
    assert_includes(&http.call("access.get_api_key", None).await.unwrap().unwrap(), json!("$regex:^[0-9a-f]{32}$"));

    // A page on another site gets nothing from the trusted network...
    let evil = "http://evil.example";
    assert_error(&http.get("/server/info").header("Origin", evil).send().await, 401, Some("Unauthorized"));
    // ...but a key still works, and its role decides.
    let info = http.get("/server/info").header("Origin", evil).header("X-Api-Key", &viewer).send().await;
    assert_includes(&info.unwrap(), json!({"klippy_connected": true}));
    let user = http.get("/access/user").header("X-Api-Key", &viewer).send().await;
    assert_includes(&user.unwrap(), json!({"username": "_API_KEY_USER_"}));
    assert_error(
        &http.post("/printer/print/pause").header("X-Api-Key", &viewer).send().await,
        403,
        Some(
            "Only an operator or admin can pause the print. This connection has the viewer role, from its API \
             key, so it can watch the printer but can't control it.",
        ),
    );
    let gcode = http.post("/printer/gcode/script").query("script=G28").header("X-Api-Key", &viewer).send().await;
    assert_error(&gcode, 403, None);
    let unknown = http.get("/server/info").header("X-Api-Key", "0123456789abcdef0123456789abcdef").send().await;
    assert_error(&unknown, 401, Some("Invalid API Key"));

    // After a rotation, the old key fails and the new one works.
    let rotated = http.post("/orrery/access/key/rotate").json(json!({"name": "dashboard"})).send().await;
    let rotated = text(&rotated.unwrap(), "key");
    let old = http.get("/server/info").header("X-Api-Key", &viewer).send().await;
    assert_error(&old, 401, Some("Invalid API Key"));
    let new = http.get("/server/info").header("X-Api-Key", &rotated).send().await;
    assert_includes(&new.unwrap(), json!({"klippy_connected": true}));
}

/// Failed logins lock out the address they came from, and only that address.
#[tokio::test]
async fn failed_logins_lock_out_the_address_they_came_from_and_only_that() {
    let orrery = Orrery::new()
        .moonraker_conf("[authorization]\ntrusted_clients:\n  127.0.0.0/8\nmax_login_attempts: 2\n")
        .start()
        .await;
    let http = orrery.http();
    let created = http.call("access.post_user", Some(&json!({"username": "alice", "password": "secret1"}))).await;
    assert_includes(&created.unwrap().unwrap(), json!({"username": "alice"}));
    let login = |from: &'static str, username: &'static str, password: &'static str| {
        http.post("/access/login")
            .header("X-Forwarded-For", from)
            .json(json!({"username": username, "password": password}))
            .send()
    };
    assert_error(&login("10.1.1.1", "alice", "wrong").await, 401, Some("Wrong user name or password"));
    assert_error(&login("10.1.1.1", "nobody", "wrong").await, 401, Some("Wrong user name or password"));
    // Now even the right password is refused from that address.
    assert_error(
        &login("10.1.1.1", "alice", "secret1").await,
        401,
        Some("Too many failed logins from this address. Try again in 15 minutes."),
    );
    assert_includes(&login("10.2.2.2", "alice", "secret1").await.unwrap(), json!({"username": "alice"}));
}

/// A one-shot token gives one download its permissions, from the same address, once.
#[tokio::test]
async fn a_oneshot_token_gives_one_download_from_the_same_address_once() {
    let orrery = Orrery::new()
        .moonraker_conf("[authorization]\ntrusted_clients:\n  127.0.0.0/8\n")
        .file("gcodes/cube.gcode", "G28\n")
        .start()
        .await;
    let http = orrery.http();
    // The test connects from 127.0.0.1, which also makes it a trusted proxy, so X-Forwarded-For
    // names a client that has no role from its network.
    let created = http.call("access.post_user", Some(&json!({"username": "alice", "password": "secret1"}))).await;
    assert_includes(&created.unwrap().unwrap(), json!({"username": "alice"}));
    let login = http
        .post("/access/login")
        .header("X-Forwarded-For", "10.1.1.1")
        .json(json!({"username": "alice", "password": "secret1"}))
        .send()
        .await;
    let bearer = format!("Bearer {}", text(&login.unwrap(), "token"));
    let oneshot = || async {
        let token =
            http.get("/access/oneshot_token").header("X-Forwarded-For", "10.1.1.1").header("Authorization", &bearer);
        let token = token.send().await.unwrap();
        assert_includes(&token, json!("$regex:^[A-Z2-7]{32}$"));
        token.as_str().unwrap().to_owned()
    };

    assert_eq!(download(&http, "gcodes/cube.gcode", "10.1.1.1").await.status, 401);
    let once = oneshot().await;
    let first = download(&http, &format!("gcodes/cube.gcode?token={once}"), "10.1.1.1").await;
    assert_eq!((first.status, first.body.as_slice()), (200, b"G28\n".as_slice()));
    // Used up.
    assert_eq!(download(&http, &format!("gcodes/cube.gcode?token={once}"), "10.1.1.1").await.status, 401);
    // From another address.
    let other = oneshot().await;
    assert_eq!(download(&http, &format!("gcodes/cube.gcode?token={other}"), "10.2.2.2").await.status, 401);
    // Expired after 5 seconds.
    let late = oneshot().await;
    tokio::time::sleep(std::time::Duration::from_millis(5500)).await;
    assert_eq!(download(&http, &format!("gcodes/cube.gcode?token={late}"), "10.1.1.1").await.status, 401);
}

/// A network with the operator role prints, but can't change config or the machine.
#[tokio::test]
async fn a_network_with_the_operator_role_prints_but_cant_change_config_or_the_machine() {
    for transport in [Transport::Ws, Transport::Http] {
        let orrery = Orrery::new()
            .orrery_toml("[authorization.networks]\noperator = [\"127.0.0.0/8\"]\n")
            .file("config/printer.cfg", "[printer]\n")
            .file("gcodes/cube.gcode", "G28\n")
            .klippy("ready")
            .start()
            .await;
        let client = orrery.client(transport).await;
        assert_includes(&client.call_ok("access.info", json!(null)).await, json!({"trusted": true}));
        assert_includes(
            &client.call_ok("server.files.list", json!({"root": "config"})).await,
            json!({"$contains": [{"path": "printer.cfg"}]}),
        );
        if transport == Transport::Ws {
            for path in ["config/printer.cfg", "gcodes/../config/printer.cfg"] {
                assert_error(&client.call("server.files.delete_file", json!({"path": path})).await, 403, None);
            }
        }
        let to_config = json!({"source": "gcodes/cube.gcode", "dest": "config/cube.cfg"});
        assert_error(&client.call("server.files.copy", to_config).await, 403, None);
        let to_gcodes = json!({"source": "gcodes/cube.gcode", "dest": "gcodes/copy.gcode"});
        assert_includes(&client.call_ok("server.files.copy", to_gcodes).await, json!({"item": {"path": "copy.gcode"}}));
        assert_error(
            &client.call("machine.reboot", json!(null)).await,
            403,
            Some(
                "Only an admin can reboot the printer's computer. This connection has the operator role, from its \
                 network, so it can print but can't change the printer's setup.",
            ),
        );
        assert_error(&client.call("access.get_api_key", json!(null)).await, 403, None);
        let theme = json!({"namespace": "fluidd", "key": "theme", "value": "dark"});
        assert_includes(&client.call_ok("server.database.post_item", theme).await, json!({"namespace": "fluidd"}));
    }
}

/// A trusted proxy names the user it logged in, who gets their role from orrery.toml.
#[tokio::test]
async fn a_trusted_proxy_names_the_user_who_gets_their_role_from_orrery_toml() {
    let orrery = Orrery::new()
        .orrery_toml(
            r#"
[authorization]
trusted_proxies = ["127.0.0.1"]
[authorization.networks]
viewer = ["192.168.1.0/24"]
[authorization.users]
admin = ["printer-admin"]
operator = ["olive"]
[authorization.proxy_login]
"#,
        )
        .start()
        .await;
    let http = orrery.http();
    // The test connects from 127.0.0.1, the trusted proxy, and names the client with
    // X-Forwarded-For. 10.1.1.1 has no role from its network.
    let get = |path: &'static str, from: &'static str, user: Option<&'static str>| {
        let request = http.get(path).header("X-Forwarded-For", from);
        match user {
            Some(user) => request.header("X-Forwarded-User", user),
            None => request,
        }
    };
    let admin = Some("printer-admin");
    assert_error(&get("/server/info", "10.1.1.1", None).send().await, 401, None);
    let info = get("/server/info", "10.1.1.1", admin).send().await;
    assert_includes(&info.unwrap(), json!({"klippy_connected": false}));
    let user = get("/access/user", "10.1.1.1", admin).send().await;
    assert_includes(
        &user.unwrap(),
        json!({"username": "printer-admin", "source": "proxy", "created_on": "$type:number"}),
    );
    // Trusted, so Fluidd skips its login screen.
    let access = get("/access/info", "10.1.1.1", admin).send().await;
    assert_includes(&access.unwrap(), json!({"trusted": true, "login_required": false}));
    // Proxy users aren't stored, so they aren't listed.
    let users = get("/access/users/list", "10.1.1.1", admin).send().await;
    assert_includes(&users.unwrap(), json!({"users": {"$excludes": [{"username": "printer-admin"}]}}));
    // olive is an operator, so she can't list users.
    assert_error(&get("/access/users/list", "10.1.1.1", Some("olive")).send().await, 403, None);
    // A user orrery.toml doesn't list gets no role.
    assert_error(
        &get("/server/info", "10.1.1.1", Some("mallory")).send().await,
        403,
        Some("orrery.toml doesn't give the user mallory a role. An admin can add them under [authorization.users]."),
    );
    // A login only adds permissions: a viewer network's client logged in as printer-admin is
    // admin.
    let users = get("/access/users/list", "192.168.1.5", admin).send().await;
    assert_includes(&users.unwrap(), json!({"users": "$type:array"}));

    let post = |path: &'static str| {
        http.post(path).header("X-Forwarded-For", "10.1.1.1").header("X-Forwarded-User", "printer-admin")
    };
    assert_error(
        &post("/access/logout").send().await,
        400,
        Some("printer-admin logged in through the proxy, so log out there. For oauth2-proxy, that's /oauth2/sign_out."),
    );
    let password = post("/access/user/password").json(json!({"password": "a", "new_password": "bbbbbbbb"}));
    assert_error(&password.send().await, 400, None);
}

/// Users get their roles from orrery.toml, and a login only adds permissions.
#[tokio::test]
async fn users_get_their_roles_from_orrery_toml_and_a_login_only_adds_permissions() {
    let orrery = Orrery::new()
        .orrery_toml(
            r#"
[authorization.networks]
admin = ["127.0.0.0/8"]
[authorization.keys]
viewer = ["dash"]
[authorization.users]
operator = ["olive"]
"#,
        )
        .klippy("ready")
        .start()
        .await;
    let http = orrery.http();
    let client = orrery.client(Transport::Http).await;
    // The test is admin by its network. Requests that send the viewer key are judged by the key
    // instead, so a login on top of it shows what the user's role adds.
    let viewer = text(&http.get("/orrery/access/key/get").query("name=dash").send().await.unwrap(), "key");
    for username in ["olive", "kid"] {
        let created = client.call("access.post_user", json!({"username": username, "password": "pw1"})).await;
        assert_includes(&created.unwrap(), json!({"username": username, "action": "user_created"}));
    }
    assert_error(
        &client.call("access.post_user", json!({"username": "dash", "password": "pw1"})).await,
        400,
        Some("dash is the name of a key in orrery.toml's [authorization.keys], so a user can't have it"),
    );
    assert_includes(
        &client.call("access.users.list", json!({})).await.unwrap(),
        json!({"users": [
            {"username": "olive", "source": "moonraker"},
            {"username": "kid", "source": "moonraker"},
            {"username": "dash", "source": "orrery"},
            {"username": "moonraker", "source": "orrery"},
        ]}),
    );
    // A failed login doesn't say which part was wrong.
    for (username, password) in [("olive", "wrong"), ("nobody", "pw1")] {
        let login = client.call("access.login", json!({"username": username, "password": password})).await;
        assert_error(&login, 401, Some("Wrong user name or password"));
    }
    assert_error(
        &client.call("access.login", json!({"username": "kid", "password": "pw1"})).await,
        403,
        Some("orrery.toml doesn't give the user kid a role. An admin can add them under [authorization.users]."),
    );
    let login = client.call("access.login", json!({"username": "olive", "password": "pw1"})).await;
    let bearer = format!("Bearer {}", text(&login.unwrap(), "token"));

    // The viewer key alone can't touch the history; with olive's login, the connection is an
    // operator.
    let reset = http.post("/server/history/reset_totals").header("X-Api-Key", &viewer);
    assert_error(&reset.send().await, 403, None);
    let reset = http.post("/server/history/reset_totals").header("X-Api-Key", &viewer).header("Authorization", &bearer);
    reset.send().await.unwrap();
    let reboot = http.post("/machine/reboot").header("X-Api-Key", &viewer).header("Authorization", &bearer);
    assert_error(
        &reboot.send().await,
        403,
        Some(
            "Only an admin can reboot the printer's computer. This connection has the operator role, from its \
             login, so it can print but can't change the printer's setup.",
        ),
    );
    let user = http.get("/access/user").header("X-Api-Key", &viewer).header("Authorization", &bearer);
    assert_includes(&user.send().await.unwrap(), json!({"username": "olive"}));

    // A new password ends the user's other sessions.
    let password = http
        .post("/access/user/password")
        .json(json!({"password": "pw1", "new_password": "pw2"}))
        .header("Authorization", &bearer);
    assert_includes(&password.send().await.unwrap(), json!({"username": "olive", "action": "user_password_reset"}));
    assert_error(&http.get("/access/user").header("Authorization", &bearer).send().await, 401, None);
    let login = client.call("access.login", json!({"username": "olive", "password": "pw2"})).await;
    assert_includes(&login.unwrap(), json!({"username": "olive"}));
    assert_includes(
        &client.call("access.info", json!({})).await.unwrap(),
        json!({"available_sources": ["moonraker"], "trusted": true}),
    );
}
