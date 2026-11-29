//! What `server.info` tells clients about Orrery: its capabilities, and the Moonraker version.

use orrery_testkit::{Orrery, assert_includes};
use serde_json::json;

/// A client checks capabilities instead of comparing versions (docs/capabilities.md).
/// `file_formats` follows orrery.toml: a reader turned off isn't listed, and one added is.
#[tokio::test]
async fn capabilities_list_the_file_formats_orrery_toml_turns_on() {
    let orrery = Orrery::new()
        .orrery_toml(
            r#"
[reader.gcode_3mf]
enabled = false

[reader.gx]
extension = ".gx"
command = ["/bin/false"]
"#,
        )
        .start()
        .await;
    let expected = json!({
        "capabilities": {
            "$exact": true,
            "file_info": {"$exact": true, "version": 1},
            "download_content": {"$exact": true, "version": 1},
            "webcams": {"$exact": true, "version": 1},
            "orrery_api_keys": {
                "$exact": true,
                "version": 1,
                "roles": ["viewer", "operator", "admin"],
                "methods": ["list", "get", "rotate", "create", "delete", "set_role"],
            },
            "file_formats": {
                "$exact": true,
                "version": 1,
                "formats": [
                    {"name": "gcode", "extensions": [".gcode", ".g", ".gco", ".nc"]},
                    {"name": "ufp", "extensions": [".ufp"]},
                    {"name": "bgcode", "extensions": [".bgcode"]},
                    {"name": "gx", "extensions": [".gx"]},
                ],
            },
        },
    });

    let info = orrery.ws().await.call_ok("server.info", None).await;
    assert_includes(&info, expected.clone());
    let info = orrery.http().request("GET", "/server/info", None, None, &[]).await.unwrap().unwrap();
    assert_includes(&info, expected);
}

/// `[server] config_edits = false` turns off create, delete and set_role, which edit
/// orrery.toml; list, get and rotate change only the database
/// (docs/design/2026-11-29-key-management.md).
#[tokio::test]
async fn without_config_edits_api_keys_list_only_the_methods_that_leave_orrery_toml() {
    let orrery = Orrery::new().orrery_toml("[server]\nconfig_edits = false\n").start().await;
    let expected = json!({
        "capabilities": {
            "orrery_api_keys": {
                "$exact": true,
                "version": 1,
                "roles": ["viewer", "operator", "admin"],
                "methods": ["list", "get", "rotate"],
            },
        },
    });

    let info = orrery.ws().await.call_ok("server.info", None).await;
    assert_includes(&info, expected.clone());
    let info = orrery.http().request("GET", "/server/info", None, None, &[]).await.unwrap().unwrap();
    assert_includes(&info, expected);
}

/// Mobileraker reads cameras from Moonraker's webcam API only from v0.8.0-80, and can't parse
/// orrery-v0.2.0 (mobileraker/common/lib/data/repository/webcam_info_repository.dart). With
/// `[moonraker_compat] moonraker_version` unset, a client that identifies as
/// Mobileraker-<os>, as Mobileraker does before it asks for server.info, is told
/// v0.9.0-0-orrery-<version>, and the others Orrery's own version.
#[tokio::test]
async fn mobileraker_is_told_a_moonraker_version_so_it_uses_the_webcam_api() {
    let orrery = Orrery::new().start().await;
    let ws = orrery.ws().await;
    assert_includes(&ws.call_ok("server.info", None).await, json!({"moonraker_version": "$regex:^orrery-v"}));

    let identify = json!({
        "client_name": "Mobileraker-android",
        "version": "2.9.0-1",
        "type": "mobile",
        "url": "www.mobileraker.com",
    });
    let identified = ws.call_ok("server.connection.identify", Some(identify)).await;
    assert_includes(&identified, json!({"connection_id": "$type:number"}));
    assert_includes(
        &ws.call_ok("server.info", None).await,
        json!({"moonraker_version": "$regex:^v0\\.9\\.0-0-orrery-v[0-9]"}),
    );

    // Another connection, which hasn't identified as Mobileraker, still gets Orrery's version.
    let other = orrery.ws().await;
    assert_includes(&other.call_ok("server.info", None).await, json!({"moonraker_version": "$regex:^orrery-v"}));
}

/// A `[moonraker_compat] moonraker_version` that's set is what every client is told, as
/// written.
#[tokio::test]
async fn a_moonraker_version_that_is_set_goes_to_every_client() {
    let orrery =
        Orrery::new().orrery_toml("[moonraker_compat]\nmoonraker_version = \"v0.11.0-0-gabcdef0\"\n").start().await;
    let info = orrery.ws().await.call_ok("server.info", None).await;
    assert_includes(&info, json!({"moonraker_version": "v0.11.0-0-gabcdef0"}));
}
