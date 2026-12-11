//! What `server.info` tells clients about Orrery: its capabilities, and the Moonraker version.

use orrery_testkit::{Orrery, assert_includes};
use serde_json::json;

/// A client checks capabilities instead of comparing versions (docs/capabilities.md).
/// `file_formats` follows orrery.toml: a format processor turned off isn't listed, and one added is.
#[tokio::test]
async fn capabilities_list_the_file_formats_orrery_toml_turns_on() {
    let orrery = Orrery::new()
        .orrery_toml(
            r#"
[processor.gcode_3mf]
enabled = false

[processor.gx]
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
            "file_processing": {"$exact": true, "version": 1},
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
                    {"name": "bgcode", "extensions": [".bgcode"]},
                    {"name": "ufp", "extensions": [".ufp"]},
                    {"name": "gx", "extensions": [".gx"]},
                ],
            },
        },
    });

    let info = orrery.ws().await.call_ok("server.info", None).await;
    assert_includes(&info, expected.clone());
    let info = orrery.http().get("/server/info").send().await.unwrap();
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
    let info = orrery.http().get("/server/info").send().await.unwrap();
    assert_includes(&info, expected);
}

/// Mobileraker reads cameras from Moonraker's webcam API only from v0.8.0-80, and can't parse
/// orrery-v0.2.0 (mobileraker/common/lib/data/repository/webcam_info_repository.dart). With
/// `[moonraker_compat] override_version` unset, a client that identifies as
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

/// A `[moonraker_compat] override_version` that's set is what every client is told, as
/// written.
#[tokio::test]
async fn a_moonraker_version_that_is_set_goes_to_every_client() {
    let orrery =
        Orrery::new().orrery_toml("[moonraker_compat]\noverride_version = \"v0.11.0-0-gabcdef0\"\n").start().await;
    let info = orrery.ws().await.call_ok("server.info", None).await;
    assert_includes(&info, json!({"moonraker_version": "v0.11.0-0-gabcdef0"}));
}

#[tokio::test]
async fn analysis_component_is_listed_only_when_compat_and_estimator_are_active() {
    // Default: klipper_estimator is off -> no "analysis" component.
    let orrery_off = Orrery::new().start().await;
    let info_off = orrery_off.ws().await.call_ok("server.info", None).await;
    let comps_off = info_off["components"].as_array().unwrap();
    assert!(!comps_off.iter().any(|c| c == "analysis"), "unexpected analysis: {comps_off:?}");

    // [presets] klipper_estimator = true + [moonraker_compat] -> "analysis" component present.
    let orrery_on = Orrery::new()
        .orrery_toml("[moonraker_compat]\nenabled = true\n[presets]\nklipper_estimator = true\n")
        .start()
        .await;
    let info_on = orrery_on.ws().await.call_ok("server.info", None).await;
    let comps_on = info_on["components"].as_array().unwrap();
    assert!(comps_on.iter().any(|c| c == "analysis"), "missing analysis: {comps_on:?}");

    // [moonraker_compat] enabled = false even with klipper_estimator -> no "analysis" component.
    let orrery_no_compat = Orrery::new()
        .orrery_toml("[moonraker_compat]\nenabled = false\n[presets]\nklipper_estimator = true\n")
        .start()
        .await;
    let info_no_compat = orrery_no_compat.ws().await.call_ok("server.info", None).await;
    let comps_no_compat = info_no_compat["components"].as_array().unwrap();
    assert!(
        !comps_no_compat.iter().any(|c| c == "analysis"),
        "unexpected analysis when compat disabled: {comps_no_compat:?}"
    );
}
