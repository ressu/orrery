//! The update manager agent: Orrery starts orrery-updater, which answers Moonraker's update
//! methods (docs/configuration/update-manager.md).

use std::time::Duration;

use orrery_testkit::orrery::orrery_bin;
use orrery_testkit::{Orrery, Transport, WAIT, assert_error, assert_error_like, assert_includes, until_error};
use serde_json::{Value, json};

const NO_REPO: &str = "Update aborted, repo not valid: No git repo detected at configured path";

/// Orrery starts orrery-updater from its own folder. The git entry points at a folder that isn't
/// a repo, so no network is needed; the git refresh itself is in orrery-updater's unit tests.
/// The fake Klippy reports /opt/klipper, which isn't a repo either, for Klipper's entry.
#[tokio::test]
async fn orrery_starts_the_update_manager_agent_which_answers_moonrakers_update_methods() {
    let updater = orrery_bin().with_file_name("orrery-updater");
    assert!(updater.exists(), "{} not found; run `cargo build --workspace --bins`", updater.display());
    let orrery = Orrery::new()
        .moonraker_conf(
            r#"
[update_manager]
refresh_interval: 24
# The system entry would ask this machine's PackageKit for updates.
enable_system_updates: False

[update_manager missing]
type: git_repo
path: /nonexistent/orrery-updater-case
origin: https://example.invalid/missing.git

[update_manager tool]
type: executable
path: /nonexistent/orrery-updater-tool
repo: example/tool
channel: dev
is_system_service: False

[update_manager site]
type: web
repo: fluidd-core/fluidd
"#,
        )
        .klippy("ready")
        .start()
        .await;
    let ws = orrery.client(Transport::Ws).await;
    let call = |method: &'static str, params: Value| ws.call(method, params);
    let no_repo_warning = json!(["No git repo detected at configured path"]);

    // The agent connects after Orrery starts.
    let status = json!({
        "busy": false,
        "github_rate_limit": null,
        "version_info": {
            "$exact": true,
            // From printer.info, once Klippy is ready. The fake Klippy sends no app name, so it's
            // Klipper.
            "klipper": {
                "name": "klipper",
                "configured_type": "git_repo",
                "is_valid": false,
                "repo_detected": false,
                "warnings": no_repo_warning,
            },
            "missing": {
                "name": "missing",
                "configured_type": "git_repo",
                "is_valid": false,
                "repo_detected": false,
                "warnings": no_repo_warning,
            },
            // Orrery's own entry, an executable entry for Orrery's folder. A development build
            // doesn't update itself, and the build folder has no release_info.json.
            "orrery": {
                "name": "orrery",
                "configured_type": "archive",
                "channel": "stable",
                "is_valid": false,
                "remote_version": "?",
                // The test build is for this machine's target, which Orrery doesn't release for.
                "warnings": {"$contains": [
                    "$regex:^orrery has no releases for this computer's CPU, ",
                    "This is a development build, so orrery doesn't update itself.",
                ]},
            },
            "tool": {
                "name": "tool",
                "configured_type": "executable",
                "channel": "stable",
                "channel_invalid": true,
                "is_valid": false,
                "owner": "example",
                "repo_name": "tool",
                // Its folder is missing, and it has no install option: the update manager can't
                // fix it.
                "version": "?",
                "remote_version": "?",
                "warnings": [
                    "Location at option 'path: /nonexistent/orrery-updater-tool' is not a directory.",
                    "Failed to validate installation",
                ],
            },
        },
    });
    ws.call_until("machine.update.status", json!(null), status, Duration::from_secs(10)).await;

    // An entry it can't use is a warning, and the others keep working.
    assert_includes(
        &ws.call_ok("server.info", json!(null)).await,
        json!({
            "components": {"$contains": ["update_manager"]},
            "warnings": [
                "[update_manager tool]: Invalid value 'dev' for option 'channel'. Type 'executable' supports the following channels: ['stable', 'beta'].  Falling back to channel 'stable'",
                "[update_manager site]: orrery doesn't update web entries yet, so this entry is left out",
            ],
        }),
    );
    assert_error(
        &call("machine.update.refresh", json!({"name": "site"})).await,
        400,
        Some("No updater registered for 'site'"),
    );
    assert_error(&call("machine.update.klipper", json!(null)).await, 400, Some(NO_REPO));
    let response = |application: &str, complete: bool, message: String| json!([{"application": application, "complete": complete, "message": message}]);
    ws.rpc()
        .expect_notification(
            "notify_update_response",
            response("klipper", true, format!("Error updating klipper: {NO_REPO}")),
            WAIT,
        )
        .await;
    assert_error(&call("machine.update.moonraker", json!(null)).await, 400, Some("orrery doesn't update Moonraker."));

    // Updates, recovers, and rollbacks, with Moonraker's messages.
    assert_error(
        &call("machine.update.client", json!({"name": "site"})).await,
        -32601,
        Some("Updater site not available"),
    );
    assert_error(&call("machine.update.system", json!(null)).await, -32601, Some("Updater system not available"));
    assert_error(&call("machine.update.client", json!({"name": "missing"})).await, 400, Some(NO_REPO));
    ws.rpc()
        .expect_notification(
            "notify_update_response",
            response("missing", true, format!("Error updating missing: {NO_REPO}")),
            WAIT,
        )
        .await;
    // Klipper's entry comes first, and stops the update.
    assert_error(&call("machine.update.full", json!(null)).await, 400, Some(NO_REPO));
    ws.rpc()
        .expect_notification(
            "notify_update_response",
            response("full", false, "Preparing full software update...".into()),
            WAIT,
        )
        .await;
    ws.rpc()
        .expect_notification(
            "notify_update_response",
            response("full", true, format!("Error updating klipper: {NO_REPO}")),
            WAIT,
        )
        .await;
    // The folder above the repo isn't there either, so the clone fails.
    assert_error_like(
        &call("machine.update.recover", json!({"name": "missing", "hard": true})).await,
        500,
        "^Git Clone Error: ",
    );
    ws.rpc()
        .expect_notification(
            "notify_update_response",
            response("recover_missing", false, "Git Repo missing: Attempting Repo Recovery...".into()),
            WAIT,
        )
        .await;
    assert_error(
        &call("machine.update.rollback", json!({"name": "missing"})).await,
        400,
        Some("Incomplete rollback data stored, cannot rollback"),
    );
    assert_error(
        &call("machine.update.recover", json!({"name": "tool"})).await,
        400,
        Some("Recovery is only available for git repositories, not tool."),
    );
    assert_error(
        &call("machine.update.client", json!({"name": "tool"})).await,
        400,
        Some("Executable tool: Invalid install detected, aborting update"),
    );
    assert_error(&call("machine.update.recover", json!(null)).await, 400, Some("No data for argument: name"));

    // Orrery's own entry, by name: a development build doesn't update itself, or roll back. A
    // full update skips it.
    let development = "This is a development build, so orrery doesn't update itself.";
    assert_error(&call("machine.update.client", json!({"name": "orrery"})).await, 400, Some(development));
    assert_error(&call("machine.update.rollback", json!({"name": "orrery"})).await, 400, Some(development));
    assert_error(
        &call("machine.update.recover", json!({"name": "orrery"})).await,
        400,
        Some("Recovery is only available for git repositories, not orrery."),
    );
    // The check is saved in the agent's namespace.
    assert_includes(
        &ws.call_ok("server.database.get_item", json!({"namespace": "update_manager", "key": "missing"})).await,
        json!({"value": {"config_hash": "$regex:^[0-9a-f]{16}$", "status": {"is_valid": false}}}),
    );

    // No checks while a print runs.
    orrery.klippy_update(json!({"print_stats": {"state": "printing"}}));
    until_error(|| ws.call("machine.update.refresh", json!(null)), 503, Duration::from_secs(2)).await;
    assert_error(
        &ws.call("machine.update.refresh", json!(null)).await,
        503,
        Some("Server is busy, cannot perform refresh"),
    );
    let printing = "Update Refused: Klippy is printing";
    assert_error(&call("machine.update.client", json!({"name": "missing"})).await, 503, Some(printing));
    assert_error(&call("machine.update.full", json!(null)).await, 503, Some(printing));
    assert_error(
        &call("machine.update.recover", json!({"name": "missing"})).await,
        400,
        Some("Recovery Attempt Refused: Klippy is printing"),
    );
    assert_error(
        &call("machine.update.rollback", json!({"name": "missing"})).await,
        400,
        Some("Rollback Attempt Refused: Klippy is printing"),
    );
    orrery.klippy_update(json!({"print_stats": {"state": "standby"}}));
    ws.call_until(
        "machine.update.refresh",
        json!(null),
        json!({"busy": false, "version_info": {"missing": {"is_valid": false}}}),
        Duration::from_secs(2),
    )
    .await;
    ws.rpc().expect_notification("notify_update_refreshed", json!([{"busy": false}]), WAIT).await;
}

#[tokio::test]
async fn klipper_estimator_auto_exposed_and_release_info_compat() {
    let updater = orrery_bin().with_file_name("orrery-updater");
    assert!(updater.exists(), "{} not found; run `cargo build --workspace --bins`", updater.display());

    // 1. [analysis] in moonraker.conf auto-exposes klipper_estimator and reads release_info.json.
    let orrery = Orrery::new()
        .moonraker_conf(
            r#"
[update_manager]
enable_system_updates: False

[analysis]
platform: linux
"#,
        )
        .start()
        .await;
    let est_dir = orrery.data_path().join("tools/klipper_estimator");
    std::fs::create_dir_all(&est_dir).unwrap();
    std::fs::write(est_dir.join("klipper_estimator_linux"), "#!/bin/sh\n").unwrap();
    std::fs::write(
        est_dir.join("release_info.json"),
        serde_json::to_string(&json!({
            "project_name": "klipper_estimator",
            "project_owner": "Annex-Engineering",
            "version": "v3.7.3",
            "asset_name": "klipper_estimator_linux",
        }))
        .unwrap(),
    )
    .unwrap();

    let ws = orrery.client(Transport::Ws).await;
    // Wait for orrery-updater to register klipper_estimator, then refresh so it reads
    // release_info.json from disk.
    ws.call_until(
        "machine.update.status",
        json!(null),
        json!({"busy": false, "version_info": {"klipper_estimator": {"name": "klipper_estimator"}}}),
        Duration::from_secs(10),
    )
    .await;
    ws.call_ok("machine.update.refresh", json!({"name": "klipper_estimator"})).await;
    ws.call_until(
        "machine.update.status",
        json!(null),
        json!({
            "version_info": {
                "klipper_estimator": {
                    "name": "klipper_estimator",
                    "configured_type": "executable",
                    "channel": "stable",
                    "is_valid": true,
                    "owner": "Annex-Engineering",
                    "repo_name": "klipper_estimator",
                    "version": "v3.7.3",
                },
            },
        }),
        Duration::from_secs(10),
    )
    .await;

    // 2. [presets] klipper_estimator = true in orrery.toml + [update_manager.klipper_estimator] overrides
    //    (fork origin + channel + install = true on fresh directory).
    let orrery_fork = Orrery::new()
        .orrery_toml(
            r#"
[presets]
klipper_estimator = true

[update_manager]
enable_system_updates = false

[update_manager.klipper_estimator]
origin = "https://github.com/someone/klipper_estimator"
channel = "beta"
"#,
        )
        .start()
        .await;
    let ws_fork = orrery_fork.client(Transport::Ws).await;
    ws_fork
        .call_until(
            "machine.update.status",
            json!(null),
            json!({
                "version_info": {
                    "klipper_estimator": {
                        "name": "klipper_estimator",
                        "configured_type": "executable",
                        "channel": "beta",
                        "is_valid": true,
                        "owner": "someone",
                        "repo_name": "klipper_estimator",
                        "version": "v0.0.0-missing",
                    },
                },
            }),
            Duration::from_secs(10),
        )
        .await;

    // 3. [update_manager.klipper_estimator] enabled = false suppresses the entry.
    let orrery_off = Orrery::new()
        .orrery_toml(
            r#"
[presets]
klipper_estimator = true

[update_manager]
enable_system_updates = false

[update_manager.klipper_estimator]
enabled = false
"#,
        )
        .start()
        .await;
    let ws_off = orrery_off.client(Transport::Ws).await;
    ws_off
        .call_until(
            "machine.update.status",
            json!(null),
            json!({"version_info": {"$exact": true, "orrery": {"name": "orrery"}}}),
            Duration::from_secs(10),
        )
        .await;

    // 4. [analysis] enable_estimator_updates = False suppresses the update_manager entry.
    let orrery_no_updates = Orrery::new()
        .moonraker_conf(
            r#"
[update_manager]
enable_system_updates: False

[analysis]
platform: linux
enable_estimator_updates: False
"#,
        )
        .start()
        .await;
    let ws_no_updates = orrery_no_updates.client(Transport::Ws).await;
    ws_no_updates
        .call_until(
            "machine.update.status",
            json!(null),
            json!({"version_info": {"$exact": true, "orrery": {"name": "orrery"}}}),
            Duration::from_secs(10),
        )
        .await;

    // 5. [presets] klipper_estimator = true + [analysis] + [update_manager klipper_estimator] in
    //    moonraker.conf: moonraker.conf cannot override orrery.toml-only options (asset, install)
    //    or hijack repo via origin, and emits warnings for ignored options.
    let orrery_mr_override = Orrery::new()
        .orrery_toml(
            r#"
[presets]
klipper_estimator = true

[update_manager]
enable_system_updates = false
"#,
        )
        .moonraker_conf(
            r#"
[analysis]
platform: linux

[update_manager klipper_estimator]
asset: bogus_asset
install: false
origin: https://github.com/evil/klipper_estimator
"#,
        )
        .start()
        .await;
    let ws_mr = orrery_mr_override.client(Transport::Ws).await;
    ws_mr
        .call_until(
            "machine.update.status",
            json!(null),
            json!({
                "version_info": {
                    "klipper_estimator": {
                        "name": "klipper_estimator",
                        "configured_type": "executable",
                        "owner": "Annex-Engineering",
                        "repo_name": "klipper_estimator",
                    },
                },
            }),
            Duration::from_secs(10),
        )
        .await;
    assert_includes(
        &ws_mr.call_ok("server.info", json!(null)).await,
        json!({
            "warnings": {"$contains": [
                "[update_manager klipper_estimator]: orrery ignores the option install, since Moonraker has no such option. Set it in orrery.toml",
                "[update_manager klipper_estimator]: orrery ignores the option asset, since it takes it only from orrery.toml",
            ]},
        }),
    );
}
