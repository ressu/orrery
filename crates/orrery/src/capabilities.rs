//! `server.info`'s `capabilities`: what this server's API does, for clients to check instead of
//! comparing versions (docs/capabilities.md, docs/design/2026-11-27-capabilities.md).
//!
//! Each capability has a `version`, raised when what it enables changes in a way a client has
//! to know. Moonraker's `server.info` has no `capabilities`, so a client that finds none falls
//! back to what it does for Moonraker.

use serde_json::{Value, json};

use crate::files::VALID_GCODE_EXTS;
use crate::server::App;

pub fn capabilities(app: &App) -> Value {
    // A file handled by a format processor, such as `.ufp`, is that processor's format, not gcode.
    let gcode: Vec<&str> =
        VALID_GCODE_EXTS.iter().copied().filter(|e| !app.files.processors.handles_extension(e)).collect();
    let mut formats = vec![json!({"name": "gcode", "extensions": gcode})];
    formats.extend(
        app.files
            .processors
            .format_processors()
            .filter_map(|p| p.extension.as_deref().map(|ext| json!({"name": p.name, "extensions": [ext]}))),
    );
    json!({
        "file_info": {"version": 1},
        "download_content": {"version": 1},
        "file_formats": {"version": 1, "formats": formats},
        "file_processing": {"version": 1},
        "webcams": {"version": 1},
        "orrery_api_keys": api_keys(app),
    })
}

/// `orrery.access.key.*`: the roles a key can have, and the methods this server answers. The
/// ones that edit `orrery.toml` are there only while `[server] config_edits` lets Orrery edit it
/// (docs/design/2026-11-29-key-management.md, "Capability").
fn api_keys(app: &App) -> Value {
    let mut methods = vec!["list", "get", "rotate"];
    if app.config_edits.enabled() {
        methods.extend(["create", "delete", "set_role"]);
    }
    json!({"version": 1, "roles": ["viewer", "operator", "admin"], "methods": methods})
}
