//! The parts of Moonraker's `authorization.py` that frontends call: the `access.*` endpoints,
//! and CORS. Who may do what is in [`crate::auth`]; users and their tokens are in
//! [`crate::users`]. A client that isn't logged in is the `_TRUSTED_USER_`, or the
//! `_API_KEY_USER_` with a key, as in Moonraker. Oneshot tokens are handed out so frontends can
//! build download links, and they aren't checked yet. CORS follows `[authorization]
//! cors_domains` and the networks that have a role.

use std::net::IpAddr;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde_json::{Value, json};

use crate::api::{ApiError, ApiResult, Request, RequestType, Transports, handler};
use crate::auth::Network;
use crate::config::Config;
use crate::config_edit::KeyChange;
use crate::server::App;
use crate::users::{LOCAL_SOURCE, TokenType, Users};

pub const TRUSTED_USER: &str = "_TRUSTED_USER_";
pub const API_KEY_USER: &str = "_API_KEY_USER_";

/// When the trusted user was first seen, as Moonraker records it.
static TRUSTED_SINCE: OnceLock<f64> = OnceLock::new();

/// The source of users a trusted proxy logged in. They aren't stored.
const PROXY_SOURCE: &str = "proxy";

/// Which browser origins may call the API, after Moonraker's `check_cors`.
pub struct Cors {
    domains: Vec<Regex>,
    /// Trusted networks: an origin whose host is a trusted address is allowed too.
    trusted: Vec<Network>,
}

impl Cors {
    /// Reads `[authorization] cors_domains`. Returns the warnings Moonraker gives for domains
    /// it skips.
    pub fn new(config: &Config, trusted: Vec<Network>) -> (Self, Vec<String>) {
        let section = config.section("authorization");
        let mut warnings = Vec::new();
        let mut domains = Vec::new();
        let unsafe_wildcard = Regex::new(r"^.+\.[^:]*\*").expect("valid pattern");
        for domain in section.get_list("cors_domains") {
            if unsafe_wildcard.is_match(&domain) {
                warnings.push(format!(
                    "[authorization]: Unsafe domain '{domain}' in option 'cors_domains'. Wildcards are not \
                     permitted in the top level domain."
                ));
                continue;
            }
            if domain.ends_with('/') {
                warnings.push(format!(
                    "[authorization]: Invalid domain '{domain}' in option 'cors_domains'.  Domain's cannot \
                     contain a trailing slash."
                ));
                continue;
            }
            let pattern = domain.replace('.', "\\.").replace('*', ".*");
            match Regex::new(&format!("^(?:{pattern})$")) {
                Ok(re) => domains.push(re),
                Err(e) => {
                    warnings.push(format!("[authorization]: Invalid domain '{domain}' in option 'cors_domains': {e}"))
                }
            }
        }
        (Self { domains, trusted }, warnings)
    }

    /// Whether a request from `origin` gets CORS headers.
    pub fn allows(&self, origin: &str) -> bool {
        if self.domains.is_empty() {
            return false;
        }
        if self.domains.iter().any(|re| re.is_match(origin)) {
            return true;
        }
        // An origin whose host is a trusted IP is allowed too.
        let authority = origin
            .strip_prefix("https://")
            .or_else(|| origin.strip_prefix("http://"))
            .map(|h| h.split('/').next().unwrap_or_default());
        let host = authority.and_then(|h| {
            if let Some(rest) = h.strip_prefix('[') {
                rest.split_once(']').map(|(ip, _)| ip)
            } else {
                h.split(':').next()
            }
        });
        host.and_then(|h| h.parse::<IpAddr>().ok()).is_some_and(|ip| self.trusted.iter().any(|n| n.contains(ip)))
    }
}

pub fn register_endpoints(app: &Arc<App>) {
    let mut r = app.registry.write().expect("registry lock");
    r.register(
        "/access/user",
        &[RequestType::Get, RequestType::Post, RequestType::Delete],
        Transports::All,
        handler(user),
    );
    r.register("/access/users/list", &[RequestType::Get], Transports::All, handler(users_list));
    r.register("/access/login", &[RequestType::Post], Transports::All, handler(login));
    r.register("/access/logout", &[RequestType::Post], Transports::All, handler(logout));
    r.register("/access/refresh_jwt", &[RequestType::Post], Transports::All, handler(refresh_jwt));
    r.register("/access/user/password", &[RequestType::Post], Transports::All, handler(user_password));
    r.register("/orrery/access/user/password", &[RequestType::Post], Transports::All, handler(set_password));
    r.register("/access/oneshot_token", &[RequestType::Get], Transports::All, handler(oneshot_token));
    r.register("/access/info", &[RequestType::Get], Transports::All, handler(info));
    r.register("/access/api_key", &[RequestType::Get, RequestType::Post], Transports::All, handler(api_key));
    r.register("/orrery/access/key/get", &[RequestType::Get], Transports::All, handler(key_get));
    r.register("/orrery/access/key/list", &[RequestType::Get], Transports::All, handler(key_list));
    r.register("/orrery/access/user/list", &[RequestType::Get], Transports::All, handler(user_list));
    r.register("/orrery/access/key/rotate", &[RequestType::Post], Transports::All, handler(key_rotate));
    r.register("/orrery/access/key/create", &[RequestType::Post], Transports::All, handler(key_create));
    r.register("/orrery/access/key/delete", &[RequestType::Post], Transports::All, handler(key_delete));
    r.register("/orrery/access/key/set_role", &[RequestType::Post], Transports::All, handler(key_set_role));
}

/// Fluidd's API key: `access.get_api_key` reads it and `access.post_api_key` makes a new one,
/// as in Moonraker. It's the `moonraker` key.
async fn api_key(app: Arc<App>, req: Request) -> ApiResult {
    let name = crate::keys::MOONRAKER_KEY;
    if !app.keys.exists(name) {
        return Err(ApiError::bad_request(
            "orrery has no Moonraker API key: [moonraker_compat] legacy_key_role is off",
        ));
    }
    if req.kind == RequestType::Post {
        return rotate(&app, &req, name);
    }
    Ok(json!(app.keys.get(name)))
}

/// `orrery.access.key.get {name}`: a key's secret.
async fn key_get(app: Arc<App>, req: Request) -> ApiResult {
    let name = req.args.str("name")?;
    app.keys.get(&name).map(|s| json!({"name": name, "key": s})).ok_or_else(|| no_key(&name))
}

/// `orrery.access.key.list`: every key's name and role, without the secrets.
async fn key_list(app: Arc<App>, _req: Request) -> ApiResult {
    let keys: Vec<Value> =
        app.keys.list().into_iter().map(|(name, role)| json!({"name": name, "role": role})).collect();
    Ok(json!({"keys": keys}))
}

/// `orrery.access.user.list`: the stored users with their roles from the config, which
/// `access.users.list` doesn't show. `role` is null for a user the config gives none.
async fn user_list(app: Arc<App>, _req: Request) -> ApiResult {
    let users: Vec<Value> = app
        .users
        .list()
        .into_iter()
        .map(|u| {
            json!({
                "username": u.username,
                "source": u.source,
                "role": app.users.role_of(&u.username).ok().map(crate::auth::Role::as_str),
                "created_on": u.created_on,
                "has_tokens": u.jwt_secret.is_some(),
            })
        })
        .collect();
    Ok(json!({"users": users}))
}

/// `orrery.access.key.rotate {name}`: gives a key a new secret, and returns it.
async fn key_rotate(app: Arc<App>, req: Request) -> ApiResult {
    let name = req.args.str("name")?;
    if !app.keys.exists(&name) {
        return Err(no_key(&name));
    }
    rotate(&app, &req, &name).map(|key| json!({"name": name, "key": key}))
}

fn rotate(app: &App, _req: &Request, name: &str) -> ApiResult {
    let _guard = app.keys.lock_mutations();
    let secret = app.keys.rotate(&app.database, name)?;
    tracing::info!(target: "orrery::auth", "Rotated the key {name}");
    app.revoke_key(name, "rotated");
    Ok(json!(secret))
}

/// `orrery.access.key.create {name, role}`: lists a new key under its role in `orrery.toml`,
/// and returns its secret. The key works at once.
async fn key_create(app: Arc<App>, req: Request) -> ApiResult {
    app.config_edits.check_enabled()?;
    let name = req.args.str("name")?;
    let role = role_arg(&req)?;
    if !crate::keys::valid_name(&name) {
        return Err(ApiError::bad_request(format!("{name:?}: a key name may use letters, digits, '_' and '-'")));
    }
    if name == crate::keys::MOONRAKER_KEY {
        return Err(ApiError::bad_request(
            "The name moonraker is for Moonraker's API key, which [moonraker_compat] legacy_key_role sets",
        ));
    }
    let _guard = app.keys.lock_mutations();
    if let Ok(old) = app.keys.listed_role(&name) {
        return Err(ApiError::bad_request(format!("The key {name} is already listed under {old} in orrery.toml.")));
    }
    if app.keys.exists(&name) {
        return Err(ApiError::bad_request(format!("The key {name} already exists")));
    }
    if app.users.get(&name).is_some() || app.users.listed(&name) {
        return Err(ApiError::bad_request(format!(
            "{name} is a user's name, so a key can't have it: the user list shows keys too"
        )));
    }
    app.config_edits.edit_keys(KeyChange::Add { name: &name, role: role.as_str() })?;
    let secret = match app.keys.create(&app.database, &name, role) {
        Ok(secret) => secret,
        Err(e) => {
            let _ = app.config_edits.edit_keys(KeyChange::Remove { name: &name });
            return Err(e.into());
        }
    };
    tracing::info!(target: "orrery::auth", "Created the key {name} ({role}) in orrery.toml");
    Ok(json!({"name": name, "role": role.as_str(), "key": secret}))
}

/// `orrery.access.key.delete {name}`: takes a key out of `orrery.toml` and deletes its secret.
/// Connections that used it lose its role at once.
async fn key_delete(app: Arc<App>, req: Request) -> ApiResult {
    app.config_edits.check_enabled()?;
    let name = req.args.str("name")?;
    let _guard = app.keys.lock_mutations();
    let role = app.keys.listed_role(&name)?;
    app.config_edits.edit_keys(KeyChange::Remove { name: &name })?;
    if let Err(e) = app.keys.delete(&app.database, &name) {
        let _ = app.config_edits.edit_keys(KeyChange::Add { name: &name, role: role.as_str() });
        return Err(e.into());
    }
    tracing::info!(target: "orrery::auth", "Deleted the key {name} ({role}) from orrery.toml");
    app.revoke_key(&name, "deleted");
    Ok(json!({"name": name, "role": role.as_str()}))
}

/// `orrery.access.key.set_role {name, role}`: moves a key to another role's list in
/// `orrery.toml`. It keeps its secret, and connections that use it get the new role at once.
async fn key_set_role(app: Arc<App>, req: Request) -> ApiResult {
    app.config_edits.check_enabled()?;
    let name = req.args.str("name")?;
    let role = role_arg(&req)?;
    let _guard = app.keys.lock_mutations();
    let old = app.keys.listed_role(&name)?;
    if old != role {
        app.config_edits.edit_keys(KeyChange::Move { name: &name, role: role.as_str() })?;
        app.keys.set_role(&name, role);
        tracing::info!(target: "orrery::auth", "The key {name} has the role {role} now, instead of {old}");
        app.set_key_role(&name, role);
    }
    Ok(json!({"name": name, "role": role.as_str(), "previous_role": old.as_str(), "changed": old != role}))
}

/// The `role` argument: a role a key can have.
fn role_arg(req: &Request) -> Result<crate::auth::Role, ApiError> {
    let text = req.args.str("role")?;
    crate::auth::Role::parse(&text)
        .ok_or_else(|| ApiError::bad_request(format!("{text:?} isn't a role. Use viewer, operator, or admin")))
}

fn no_key(name: &str) -> ApiError {
    ApiError::not_found(format!("No key named {name}: keys are listed by role in orrery.toml's [authorization.keys]"))
}

/// `access.get_user`, `access.post_user`, and `access.delete_user`.
async fn user(app: Arc<App>, req: Request) -> ApiResult {
    match req.kind {
        RequestType::Post => post_user(app, req).await,
        RequestType::Delete => delete_user(app, req).await,
        _ => get_user(&app, &req),
    }
}

/// The current user. As in Moonraker, a client that isn't logged in is the API key user with a
/// key, and the trusted user otherwise.
fn get_user(app: &App, req: &Request) -> ApiResult {
    let since = *TRUSTED_SINCE.get_or_init(crate::users::now_secs);
    if req.access.from_proxy
        && let Some(name) = &req.access.user
    {
        return Ok(json!({"username": name, "source": PROXY_SOURCE, "created_on": since}));
    }
    if let Some(user) = req.access.user.as_deref().and_then(|name| app.users.get(name)) {
        return Ok(json!({
            "username": user.username,
            "source": app.compat.source_name(&user.source),
            "created_on": user.created_on,
        }));
    }
    let name = if req.access.key.is_some() { API_KEY_USER } else { TRUSTED_USER };
    Ok(json!({"username": name, "source": "moonraker", "created_on": since}))
}

fn local_logins_on(users: &Users) -> Result<(), ApiError> {
    if users.local_logins {
        return Ok(());
    }
    Err(ApiError::bad_request("Local passwords are off in orrery.toml (local_logins = false)"))
}

/// `access.post_user`: adds a local user, admin only. The user's role comes from the config.
async fn post_user(app: Arc<App>, req: Request) -> ApiResult {
    local_logins_on(&app.users)?;
    let name = req.args.str("username")?;
    let password = req.args.str("password")?;
    app.users.check_new_name(&name, |n| app.keys.exists(n))?;
    check_password_text(&password)?;
    let hash = hash_off_thread(password).await?;
    app.users.store(&app.database, Users::new_local(&name, hash))?;
    let has_role = match app.users.role_of(&name).ok() {
        Some(role) => {
            tracing::info!(target: "orrery::auth", "Added the user {name}, with the {role} role");
            true
        }
        None => {
            tracing::warn!(
                target: "orrery::auth",
                "Added the user {name}. orrery.toml gives them no role, so they can't log in until an admin lists them under [authorization.users]"
            );
            false
        }
    };
    let (token, refresh_token) = if has_role {
        let tokens = app.users.log_in(&app.database, &name)?;
        (json!(tokens.token), json!(tokens.refresh_token))
    } else {
        (Value::Null, Value::Null)
    };
    app.notify("user_created", vec![json!({"username": name})]);
    Ok(json!({
        "username": name,
        "token": token,
        "source": app.compat.source_name(LOCAL_SOURCE),
        "refresh_token": refresh_token,
        "action": "user_created",
    }))
}

/// `access.delete_user`: admin only. The user's tokens stop working, and their open
/// connections lose their rights.
async fn delete_user(app: Arc<App>, req: Request) -> ApiResult {
    let name = req.args.str("username")?;
    if req.access.user.as_deref() == Some(name.as_str()) {
        return Err(ApiError::bad_request(format!("You're logged in as {name}, so you can't delete {name}")));
    }
    if app.keys.exists(&name) || name.starts_with("agent.") {
        return Err(ApiError::bad_request(format!(
            "{name} is a key, not a user. To remove it, remove it from orrery.toml's [authorization.keys]"
        )));
    }
    if !app.users.remove(&app.database, &name)? {
        return Err(ApiError::not_found(format!("No user named {name}")));
    }
    app.revoke_user(&name, None, "the user was deleted");
    app.notify("user_deleted", vec![json!({"username": name})]);
    Ok(json!({"username": name, "action": "user_deleted"}))
}

/// `access.users.list`: the stored users, and the keys, with source `orrery`. That includes
/// the `moonraker` key, which Moonraker hides as `_API_KEY_USER_`: a key that works should be
/// listed somewhere (user, 2026-11-21).
async fn users_list(app: Arc<App>, _req: Request) -> ApiResult {
    let mut users: Vec<Value> = app
        .users
        .list()
        .into_iter()
        .map(|u| json!({"username": u.username, "source": app.compat.source_name(&u.source), "created_on": u.created_on}))
        .collect();
    let since = *TRUSTED_SINCE.get_or_init(crate::users::now_secs);
    for name in &app.keys.names() {
        users.push(json!({"username": name, "source": "orrery", "created_on": since}));
    }
    Ok(json!({"users": users}))
}

/// `access.login`: checks a local user's password, and logs the connection in.
/// `access.login`, with the lockout around it: a wrong name, password, or source counts as a
/// failed login, as in Moonraker, and so does a login that's locked out.
async fn login(app: Arc<App>, req: Request) -> ApiResult {
    let client = describe_client(&req);
    if let Err(e) = app.users.check_lockout(&client) {
        tracing::info!(target: "orrery::auth", "Refused a login from {client}: it's locked out");
        return Err(e);
    }
    let result = try_login(&app, &req).await;
    match &result {
        Ok(_) => app.users.login_succeeded(&client),
        Err(e) if e.status == 401 => app.users.login_failed(&client),
        Err(_) => {}
    }
    result
}

async fn try_login(app: &Arc<App>, req: &Request) -> ApiResult {
    let name = req.args.str("username")?;
    let password = req.args.str("password")?;
    // orrery's name for local users and Moonraker's both work.
    let source = match req.args.opt_str("source")? {
        Some(name) => app.compat.parse_source(&name.to_lowercase()),
        None => LOCAL_SOURCE.to_owned(),
    };
    let client = describe_client(req);
    let refuse = |why: &str| {
        tracing::info!(target: "orrery::auth", "Refused a login as {name} from {client}: {why}");
        ApiError::new(401, "Wrong user name or password")
    };
    if source != LOCAL_SOURCE {
        tracing::info!(target: "orrery::auth", "Refused a login as {name} from {client}: orrery has no {source} source");
        return Err(ApiError::new(401, format!("orrery has no {source} login source")));
    }
    local_logins_on(&app.users)?;
    let Some(user) = app.users.get(&name) else { return Err(refuse("no such user")) };
    if user.source != LOCAL_SOURCE {
        return Err(ApiError::new(
            401,
            format!("The user {name} logs in with the {} source", app.compat.source_name(&user.source)),
        ));
    }
    let Some(stored) = user.password.clone() else { return Err(refuse("the user has no password")) };
    let checked = {
        let password = password.clone();
        let stored = stored.clone();
        tokio::task::spawn_blocking(move || crate::users::check_password(&password, &stored))
            .await
            .map_err(|e| ApiError::from(anyhow::anyhow!("password check: {e}")))?
    };
    let (ok, outdated) = checked;
    if !ok {
        return Err(refuse("wrong password"));
    }
    let role = app.users.role_of(&name).inspect_err(|_| {
        tracing::info!(target: "orrery::auth", "Refused a login as {name} from {client}: orrery.toml gives the user no role");
    })?;
    if outdated {
        let hash = hash_off_thread(password).await?;
        if app.users.upgrade_password(&app.database, &name, &stored, hash)? {
            tracing::info!(target: "orrery::auth", "Replaced the user {name}'s imported password hash with an Argon2id one");
        }
    }
    let tokens = app.users.log_in(&app.database, &name).map_err(|_| refuse("no such user"))?;
    if let Some(conn) = req.conn {
        app.set_client_user(conn, &name, role);
    }
    tracing::info!(target: "orrery::auth", "User {name} logged in from {client}, with the {role} role");
    Ok(json!({
        "username": name,
        "token": tokens.token,
        "source": app.compat.source_name(LOCAL_SOURCE),
        "refresh_token": tokens.refresh_token,
        "action": "user_logged_in",
    }))
}

/// `access.logout`: forgets the user's signing key, so their tokens stop working everywhere,
/// as in Moonraker.
async fn logout(app: Arc<App>, req: Request) -> ApiResult {
    let Some(name) = req.access.user.clone() else {
        return Err(ApiError::bad_request("No user is logged in on this connection"));
    };
    if req.access.from_proxy {
        return Err(ApiError::bad_request(format!(
            "{name} logged in through the proxy, so log out there. For oauth2-proxy, that's /oauth2/sign_out."
        )));
    }
    app.users.forget_key(&app.database, &name)?;
    app.revoke_user(&name, None, "the user logged out");
    tracing::info!(target: "orrery::auth", "User {name} logged out, from {}", describe_client(&req));
    app.notify("user_logged_out", vec![json!({"username": name})]);
    Ok(json!({"username": name, "action": "user_logged_out"}))
}

/// `access.refresh_jwt`: a new access token for a refresh token.
async fn refresh_jwt(app: Arc<App>, req: Request) -> ApiResult {
    let refresh = req.args.str("refresh_token")?;
    let name = app.users.check_token(refresh.trim(), TokenType::Refresh, true).map_err(|e| {
        tracing::info!(target: "orrery::auth", "Refused a token refresh from {}: {}", describe_client(&req), e.message);
        ApiError::new(401, format!("Invalid Refresh Token: {}", e.message))
    })?;
    let token = app.users.access_token(&name).map_err(|_| ApiError::new(401, "User not logged in"))?;
    let source = app.users.get(&name).map(|u| u.source).unwrap_or_default();
    Ok(
        json!({"username": name, "token": token, "source": app.compat.source_name(&source), "action": "user_jwt_refresh"}),
    )
}

/// `access.user.password`: a user changes their own password. Their other sessions end; this
/// connection stays logged in.
async fn user_password(app: Arc<App>, req: Request) -> ApiResult {
    local_logins_on(&app.users)?;
    let Some(name) = req.access.user.clone() else {
        return Err(ApiError::bad_request("No user is logged in on this connection"));
    };
    if req.access.from_proxy {
        return Err(ApiError::bad_request(format!(
            "{name} logged in through the proxy, so the proxy's login service keeps the password"
        )));
    }
    let password = req.args.str("password")?;
    let new_password = req.args.str("new_password")?;
    let user = app.users.get(&name).ok_or_else(|| ApiError::not_found(format!("No user named {name}")))?;
    let Some(stored) = user.password.clone().filter(|_| user.source == LOCAL_SOURCE) else {
        return Err(ApiError::bad_request(format!(
            "The user {name} logs in with the {} source, which keeps the password",
            user.source
        )));
    };
    check_password_text(&new_password)?;
    let (ok, _) = tokio::task::spawn_blocking(move || crate::users::check_password(&password, &stored))
        .await
        .map_err(|e| ApiError::from(anyhow::anyhow!("password check: {e}")))?;
    if !ok {
        return Err(ApiError::bad_request("The current password is wrong"));
    }
    replace_password(&app, &name, new_password, req.conn).await?;
    tracing::info!(target: "orrery::auth", "User {name} changed their password, from {}", describe_client(&req));
    Ok(json!({"username": name, "action": "user_password_reset"}))
}

/// `orrery.access.user.password {username, password}`: an admin sets a user's password, as
/// `orrery user password` does.
async fn set_password(app: Arc<App>, req: Request) -> ApiResult {
    let name = req.args.str("username")?;
    let password = req.args.str("password")?;
    let user = app.users.get(&name).ok_or_else(|| ApiError::not_found(format!("No user named {name}")))?;
    if user.source != LOCAL_SOURCE {
        return Err(ApiError::bad_request(format!("The user {name} logs in with the {} source", user.source)));
    }
    check_password_text(&password)?;
    replace_password(&app, &name, password, req.conn).await?;
    Ok(json!({"username": name, "action": "user_password_reset"}))
}

/// Stores a new password and a new signing key, so the user's other sessions end. `keep`
/// stays logged in.
async fn replace_password(
    app: &App,
    name: &str,
    password: String,
    keep: Option<crate::api::ConnId>,
) -> Result<(), ApiError> {
    let hash = hash_off_thread(password).await?;
    if !app.users.set_password(&app.database, name, hash)? {
        return Err(ApiError::not_found(format!("No user named {name}")));
    }
    app.revoke_user(name, keep, "the user's password changed");
    Ok(())
}

fn check_password_text(password: &str) -> Result<(), ApiError> {
    if password.is_empty() {
        return Err(ApiError::bad_request("A password can't be empty"));
    }
    Ok(())
}

async fn hash_off_thread(password: String) -> Result<String, ApiError> {
    tokio::task::spawn_blocking(move || crate::users::hash_password(&password))
        .await
        .map_err(|e| ApiError::from(anyhow::anyhow!("password hash: {e}")))?
        .map_err(ApiError::from)
}

/// Who asked, for log lines: the client's address.
fn describe_client(req: &Request) -> String {
    if req.access.client.is_empty() { req.access.source.clone() } else { req.access.client.clone() }
}

/// `access.oneshot_token`: a token for one HTTP request in the next 5 seconds, from the same
/// address, with this connection's rights, as in Moonraker. Fluidd adds it to download and
/// upload links when its connection isn't trusted.
async fn oneshot_token(app: Arc<App>, req: Request) -> ApiResult {
    // Moonraker's form: base32 of 20 random bytes.
    let token = base32(&crate::keys::random_bytes::<20>()?);
    app.auth.issue_oneshot(token.clone(), req.access.clone());
    Ok(json!(token))
}

async fn info(app: Arc<App>, req: Request) -> ApiResult {
    let local = app.compat.source_name(LOCAL_SOURCE);
    let sources: Vec<&str> = if app.users.local_logins { vec![local] } else { vec![] };
    Ok(json!({
        "default_source": local,
        "available_sources": sources,
        "login_required": app.users.force_logins,
        "trusted": req.access.trusted,
    }))
}

/// RFC 4648 base32 for input whose length is a multiple of 5, so no padding is needed.
fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::with_capacity(bytes.len() * 8 / 5);
    for chunk in bytes.chunks(5) {
        let n = chunk.iter().fold(0u64, |acc, &b| (acc << 8) | u64::from(b));
        for i in (0..8).rev() {
            out.push(ALPHABET[((n >> (i * 5)) & 31) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An Orrery with this orrery.toml, and an admin connection to call it on.
    fn app_with(toml: &str) -> (tempfile::TempDir, Arc<App>, crate::api::ConnId) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("config")).unwrap();
        let path = dir.path().join("config/orrery.toml");
        std::fs::write(&path, toml).unwrap();
        let mut config = Config::parse("[server]\n").unwrap();
        config.load_toml(&path).unwrap();
        let paths = crate::server::Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("moonraker.conf"),
            log_file: None,
            database: None,
        };
        let app = App::new(config, paths).unwrap();
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let admin = app.add_client(tx, Default::default(), crate::auth::Access::admin("test"));
        (dir, app, admin)
    }

    async fn call(app: &Arc<App>, conn: crate::api::ConnId, method: &str, params: Value) -> Value {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params, "id": 1}).to_string();
        serde_json::from_str(&app.dispatch_jsonrpc(&msg, Some(conn)).await.unwrap()).unwrap()
    }

    fn methods(app: &App) -> Value {
        crate::capabilities::capabilities(app)["orrery_api_keys"]["methods"].clone()
    }

    #[tokio::test]
    async fn keys_are_created_moved_and_deleted_in_orrery_toml() {
        let (dir, app, admin) = app_with("[authorization.keys]\n# Dashboards.\nviewer = [\"dashboard\"]\n");
        let toml = dir.path().join("config/orrery.toml");
        assert_eq!(methods(&app), json!(["list", "get", "rotate", "create", "delete", "set_role"]));

        let created =
            call(&app, admin, "orrery.access.key.create", json!({"name": "printerdash", "role": "viewer"})).await;
        let secret = created["result"]["key"].as_str().unwrap().to_owned();
        assert_eq!(created["result"]["role"], "viewer");
        assert_eq!(
            std::fs::read_to_string(&toml).unwrap(),
            "[authorization.keys]\n# Dashboards.\nviewer = [\"dashboard\", \"printerdash\"]\n"
        );

        // A connection that sent the key gets each new role at once.
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let dash = app.add_client(tx, Default::default(), app.keys.lookup(&secret).unwrap());
        assert_eq!(app.client_access(dash).role, Some(crate::auth::Role::Viewer));
        let moved =
            call(&app, admin, "orrery.access.key.set_role", json!({"name": "printerdash", "role": "operator"})).await;
        assert_eq!(
            moved["result"],
            json!({"name": "printerdash", "role": "operator", "previous_role": "viewer", "changed": true})
        );
        assert_eq!(app.client_access(dash).role, Some(crate::auth::Role::Operator));
        assert_eq!(app.keys.lookup(&secret).unwrap().role, Some(crate::auth::Role::Operator));
        let same =
            call(&app, admin, "orrery.access.key.set_role", json!({"name": "printerdash", "role": "operator"})).await;
        assert_eq!(same["result"]["changed"], false);
        assert_eq!(
            std::fs::read_to_string(&toml).unwrap(),
            "[authorization.keys]\n# Dashboards.\nviewer = [\"dashboard\"]\noperator = [\"printerdash\"]\n"
        );

        let deleted = call(&app, admin, "orrery.access.key.delete", json!({"name": "printerdash"})).await;
        assert_eq!(deleted["result"], json!({"name": "printerdash", "role": "operator"}));
        assert_eq!(app.client_access(dash).role, None);
        assert!(app.keys.lookup(&secret).is_none());
        assert!(!app.keys.exists("printerdash"));
        assert_eq!(
            std::fs::read_to_string(&toml).unwrap(),
            "[authorization.keys]\n# Dashboards.\nviewer = [\"dashboard\"]\noperator = []\n"
        );

        // What a key in [authorization.keys] can't be, or a key declared elsewhere.
        let refused = |r: &Value| r["error"]["message"].as_str().unwrap_or_default().to_owned();
        for (method, params, says) in [
            ("orrery.access.key.create", json!({"name": "dashboard", "role": "admin"}), "already listed under viewer"),
            ("orrery.access.key.create", json!({"name": "moonraker", "role": "admin"}), "Moonraker's API key"),
            ("orrery.access.key.create", json!({"name": "a b", "role": "admin"}), "letters, digits"),
            ("orrery.access.key.create", json!({"name": "x", "role": "agent"}), "isn't a role"),
            ("orrery.access.key.delete", json!({"name": "moonraker"}), "legacy_key_role"),
            ("orrery.access.key.set_role", json!({"name": "nobody", "role": "admin"}), "No key named nobody"),
        ] {
            let reply = call(&app, admin, method, params.clone()).await;
            assert!(refused(&reply).contains(says), "{method} {params}: {reply}");
        }

        // Someone else's edit stops the next one.
        std::fs::write(&toml, "[authorization.keys]\n").unwrap();
        let reply = call(&app, admin, "orrery.access.key.create", json!({"name": "late", "role": "viewer"})).await;
        assert!(refused(&reply).contains("changed since Orrery started"), "{reply}");
        assert!(!app.keys.exists("late"));
    }

    #[tokio::test]
    async fn config_edits_false_leaves_only_the_database_methods() {
        let (dir, app, admin) =
            app_with("[server]\nconfig_edits = false\n[authorization.keys]\nviewer = [\"dashboard\"]\n");
        assert_eq!(methods(&app), json!(["list", "get", "rotate"]));
        for (method, params) in [
            ("orrery.access.key.create", json!({"name": "printerdash", "role": "viewer"})),
            ("orrery.access.key.delete", json!({"name": "dashboard"})),
            ("orrery.access.key.set_role", json!({"name": "dashboard", "role": "admin"})),
        ] {
            let reply = call(&app, admin, method, params).await;
            assert!(reply["error"]["message"].as_str().unwrap().contains("config_edits is false"), "{reply}");
        }
        let rotated = call(&app, admin, "orrery.access.key.rotate", json!({"name": "dashboard"})).await;
        assert!(rotated["result"]["key"].is_string(), "{rotated}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config/orrery.toml")).unwrap(),
            "[server]\nconfig_edits = false\n[authorization.keys]\nviewer = [\"dashboard\"]\n"
        );
    }

    fn cors(text: &str) -> Cors {
        let config = Config::parse(text).unwrap();
        let (auth, _) = crate::auth::Auth::new(&config).unwrap();
        let (cors, warnings) = Cors::new(&config, auth.trusted_networks());
        assert!(warnings.is_empty(), "{warnings:?}");
        cors
    }

    #[test]
    fn cors_domains() {
        let c = cors(
            "[authorization]\ncors_domains:\n  *.local\n  https://app.fluidd.xyz\n  http://*.lan:8080\n\
             trusted_clients:\n  192.168.1.0/24\n  10.1.2.3\n",
        );
        assert!(c.allows("http://bluev2.local"));
        assert!(c.allows("https://app.fluidd.xyz"));
        assert!(!c.allows("https://app.fluidd.xyz.evil.com"));
        assert!(c.allows("http://printer.lan:8080"));
        assert!(!c.allows("http://printer.lan"));
        assert!(c.allows("http://192.168.1.50:8080"));
        assert!(c.allows("http://10.1.2.3"));
        assert!(!c.allows("http://10.1.2.4"));
        let v6 =
            cors("[authorization]\ncors_domains:\n  https://app.fluidd.xyz\ntrusted_clients:\n  ::1\n  fd00::/8\n");
        assert!(v6.allows("http://[::1]:7125"));
        assert!(v6.allows("https://[fd00::1]"));
        assert!(!v6.allows("http://[fe80::1]:7125"));
        // Without cors_domains, Moonraker sends no CORS headers at all.
        assert!(!cors("[authorization]\ntrusted_clients:\n  192.168.1.0/24\n").allows("http://192.168.1.50"));
        let (_, warnings) = Cors::new(
            &Config::parse("[authorization]\ncors_domains:\n  http://a.*\n  http://b.lan/\n").unwrap(),
            Vec::new(),
        );
        assert_eq!(warnings.len(), 2);
    }

    #[test]
    fn encodes_base32() {
        assert_eq!(base32(b"fooba"), "MZXW6YTB");
        assert_eq!(base32(&[0; 20]).len(), 32);
    }

    #[tokio::test]
    async fn login_upgrades_pbkdf2_and_replace_password_handles_missing_user() {
        let (_dir, app, admin) = app_with("");
        let mut out = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<sha2::Sha256>(b"secret", &[0x11; 32], 100_000, &mut out);
        let pbkdf2_hash = format!(
            "pbkdf2-sha256$100000${}${}",
            "11".repeat(32),
            out.iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
        app.users.store(&app.database, crate::users::Users::new_local("alice", pbkdf2_hash)).unwrap();

        let login = call(&app, admin, "access.login", json!({"username": "alice", "password": "secret"})).await;
        assert!(login["result"]["token"].is_string(), "{login}");
        let stored = app.users.get("alice").unwrap().password.unwrap();
        assert!(stored.starts_with("argon2id$"), "{stored}");

        // replace_password on a deleted user returns 404 without resurrecting it.
        app.users.remove(&app.database, "alice").unwrap();
        let err = replace_password(&app, "alice", "newpw".into(), None).await.unwrap_err();
        assert_eq!(err.status, 404);
        assert!(app.users.get("alice").is_none());
    }

    #[tokio::test]
    async fn post_user_without_role_does_not_issue_tokens() {
        let (_dir, app, admin) = app_with("[authorization.users]\nadmin = [\"sami\"]\n");
        let reply = call(&app, admin, "access.post_user", json!({"username": "kid", "password": "secret"})).await;
        assert_eq!(reply["result"]["username"], "kid");
        assert_eq!(reply["result"]["token"], Value::Null);
        assert_eq!(reply["result"]["refresh_token"], Value::Null);
        let user = app.users.get("kid").unwrap();
        assert_eq!((user.jwt_secret, user.jwk_id), (None, None));
    }

    #[tokio::test]
    async fn user_password_respects_local_logins_false() {
        let (_dir, app, _admin) = app_with("[authorization]\nlocal_logins = false\n");
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let conn = app.add_client(
            tx,
            Default::default(),
            crate::auth::Access::admin("test").with_user("sami", crate::auth::Role::Admin),
        );
        let reply = call(&app, conn, "access.user.password", json!({"password": "a", "new_password": "b"})).await;
        assert!(reply["error"]["message"].as_str().unwrap().contains("local_logins = false"), "{reply}");
    }
}
