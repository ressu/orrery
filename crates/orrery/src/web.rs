//! HTTP and websocket transport. Every registered endpoint is served at its HTTP path, and the
//! websocket at `/websocket` speaks JSON-RPC 2.0.

use std::io::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::body::{Body, Bytes, HttpBody as _};
use axum::extract::DefaultBodyLimit;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::api::{Answer, ApiError, Args, Request, RequestType, Transport};
use crate::metrics::EndpointLabel;
use crate::server::App;

pub fn router(app: Arc<App>) -> Router {
    let upload_limit = app.files.max_upload_size;
    let mut router = Router::new()
        .route("/websocket", get(websocket))
        .route("/server/files/upload", post(crate::files::http::upload).layer(DefaultBodyLimit::max(upload_limit)));
    if app.octoprint.is_some() {
        router = router.route(
            "/api/files/local",
            post(crate::files::http::octoprint_upload).layer(DefaultBodyLimit::max(upload_limit)),
        );
    }
    if app.metrics.enabled {
        router = router.route("/metrics", get(metrics));
    }
    router
        .fallback(http_request)
        .layer(axum::middleware::from_fn(compress_gzip))
        .layer(axum::middleware::from_fn_with_state(app.clone(), measure))
        .layer(axum::middleware::from_fn_with_state(app.clone(), cors))
        .with_state(app)
}

fn append_vary(headers: &mut HeaderMap, token: &str) {
    let existing: Vec<String> =
        headers.get_all(header::VARY).iter().filter_map(|v| v.to_str().ok()).map(str::to_owned).collect();
    let already =
        existing.iter().flat_map(|s| s.split(',')).map(str::trim).any(|t| t == "*" || t.eq_ignore_ascii_case(token));
    if already {
        return;
    }
    if existing.is_empty() {
        if let Ok(v) = HeaderValue::from_str(token) {
            headers.insert(header::VARY, v);
        }
    } else {
        let combined = format!("{}, {token}", existing.join(", "));
        if let Ok(v) = HeaderValue::from_str(&combined) {
            headers.insert(header::VARY, v);
        }
    }
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers.get_all(header::ACCEPT_ENCODING).iter().filter_map(|v| v.to_str().ok()).flat_map(|s| s.split(',')).any(
        |item| {
            let mut parts = item.split(';');
            let Some(coding) = parts.next().map(str::trim) else { return false };
            if !coding.eq_ignore_ascii_case("gzip") {
                return false;
            }
            for param in parts {
                if let Some((k, v)) = param.split_once('=')
                    && k.trim().eq_ignore_ascii_case("q")
                    && v.trim().parse::<f32>().is_ok_and(|q| q <= 0.0)
                {
                    return false;
                }
            }
            true
        },
    )
}

fn is_compressible_type(headers: &HeaderMap) -> bool {
    let Some(ct) = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let media = ct.split(';').next().unwrap_or("").trim();
    media.eq_ignore_ascii_case("application/json") || media.eq_ignore_ascii_case("text/plain")
}

/// Compresses buffered `application/json` and `text/plain` responses larger than 1 KiB with gzip
/// when the client accepts it. Streaming responses (unknown exact size, such as `send_file`
/// bodies > 64 KiB) are never buffered.
async fn compress_gzip(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let is_head = req.method() == Method::HEAD;
    let client_gzip = accepts_gzip(req.headers());
    let mut resp = next.run(req).await;
    if is_head
        || resp.status().is_informational()
        || matches!(resp.status(), StatusCode::NO_CONTENT | StatusCode::PARTIAL_CONTENT | StatusCode::NOT_MODIFIED)
        || resp.headers().contains_key(header::CONTENT_ENCODING)
        || !is_compressible_type(resp.headers())
    {
        return resp;
    }
    let Some(len) = resp.body().size_hint().exact() else {
        return resp;
    };
    if len <= 1024 {
        return resp;
    }
    append_vary(resp.headers_mut(), "Accept-Encoding");
    if !client_gzip {
        return resp;
    }
    let (mut parts, body) = resp.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return error_response(500, "Internal Server Error");
    };
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    if encoder.write_all(&bytes).is_ok()
        && let Ok(compressed) = encoder.finish()
        && compressed.len() < bytes.len()
    {
        parts.headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        parts.headers.insert(header::CONTENT_LENGTH, HeaderValue::from(compressed.len()));
        if let Some(etag) = parts.headers.get(header::ETAG).and_then(|v| v.to_str().ok()).map(str::to_owned)
            && !etag.starts_with("W/")
            && let Ok(weak) = HeaderValue::from_str(&format!("W/{etag}"))
        {
            parts.headers.insert(header::ETAG, weak);
        }
        return Response::from_parts(parts, Body::from(compressed));
    }
    Response::from_parts(parts, Body::from(bytes))
}

/// Counts each HTTP request for `/metrics`, under the endpoint that answered it. The websocket
/// is left out: its requests are counted one by one.
async fn measure(State(app): State<Arc<App>>, req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if !app.metrics.enabled || req.uri().path() == "/websocket" {
        return next.run(req).await;
    }
    let started = Instant::now();
    let method = RequestType::from_http(req.method().as_str()).map_or("other", RequestType::as_str);
    let path = req.uri().path();
    let fixed = match path {
        "/metrics" | "/server/files/upload" | "/api/files/local" => Some(path.to_owned()),
        _ => None,
    };
    let resp = next.run(req).await;
    let endpoint = resp.extensions().get::<EndpointLabel>().map(|l| l.0.clone()).or(fixed);
    let code = resp.status().as_u16();
    app.metrics.record_request(endpoint.as_deref().unwrap_or("other"), method, "http", code, started.elapsed());
    resp
}

/// `GET /metrics`, in Prometheus's text format. It needs `viewer`, as `machine.proc_stats` does.
async fn metrics(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let access = match request_access(&app, peer, &headers, query.as_deref()) {
        Ok(a) => a,
        Err(e) => {
            let access = refused_access(&app, peer, &headers);
            app.auth.log_refusal(&access, "GET /metrics", &e);
            return error_response(e.status, &e.message);
        }
    };
    if let Err(e) = crate::auth::authorize(&app, &access, "/metrics", RequestType::Get, &Args::default()) {
        app.auth.log_refusal(&access, "GET /metrics", &e);
        return error_response(e.status, &e.message);
    }
    let rendered = match tokio::task::spawn_blocking(move || crate::metrics::render(&app)).await {
        Ok(text) => text,
        Err(e) => return error_response(500, &format!("metrics render failed: {e}")),
    };
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")], rendered).into_response()
}

/// Adds CORS headers for allowed origins and answers their preflight requests, as Moonraker's
/// `_set_cors_headers` does.
async fn cors(State(app): State<Arc<App>>, req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let has_origin = req.headers().contains_key(header::ORIGIN);
    let origin = req.headers().get(header::ORIGIN).cloned().filter(|o| o.to_str().is_ok_and(|o| app.cors.allows(o)));
    let Some(origin) = origin else {
        let mut resp = next.run(req).await;
        if has_origin {
            append_vary(resp.headers_mut(), "Origin");
        }
        return resp;
    };
    let preflight = req.method() == Method::OPTIONS;
    let private_network =
        req.headers().get("Access-Control-Request-Private-Network").is_some_and(|v| v.as_bytes() == b"true");
    let mut resp = if preflight { StatusCode::NO_CONTENT.into_response() } else { next.run(req).await };
    let headers = resp.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    append_vary(headers, "Origin");
    if preflight {
        headers.insert(header::ACCESS_CONTROL_ALLOW_METHODS, "GET, POST, PUT, DELETE, OPTIONS".parse().expect("valid"));
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            "Origin, Accept, Content-Type, X-Requested-With, X-CRSF-Token, Authorization, X-Access-Token, X-Api-Key"
                .parse()
                .expect("valid"),
        );
        headers.insert(header::ACCESS_CONTROL_MAX_AGE, "86400".parse().expect("valid"));
        if private_network {
            headers.insert("Access-Control-Allow-Private-Network", "true".parse().expect("valid"));
        }
    }
    resp
}

async fn websocket(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    ws: WebSocketUpgrade,
) -> Response {
    let from = describe_peer(peer, app.auth.client_address(peer.ip(), &headers), &headers);
    // As in Moonraker, a websocket with a wrong key or token still opens, with no rights.
    let refused = |e: ApiError| {
        let access = refused_access(&app, peer, &headers);
        app.auth.log_refusal(&access, "the websocket", &e);
        access
    };
    let base = base_access(&app, peer, &headers).unwrap_or_else(refused);
    let base = with_oneshot(&app, base, query.as_deref());
    let base = match with_proxy_user(&app, peer, &headers, base.clone()) {
        Ok(access) => access,
        Err(e) => {
            refused(e);
            base
        }
    };
    let user = token_user(&app, &headers, query.as_deref()).unwrap_or_else(|e| {
        refused(e);
        None
    });
    ws.on_upgrade(move |socket| serve_socket(app, socket, from, base, user))
}

/// What a TCP request may do: a key's rights, when it sends `X-Api-Key`, or else a trusted
/// network's, by the client's address, as long as a browser's `Origin` is allowed. A token adds
/// its user's rights. A key or token that isn't one is an error, as in Moonraker.
pub fn request_access(
    app: &App,
    peer: SocketAddr,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<crate::auth::Access, ApiError> {
    let base = with_oneshot(app, base_access(app, peer, headers)?, query);
    let base = with_proxy_user(app, peer, headers, base)?;
    Ok(match token_user(app, headers, query)? {
        Some((name, role)) => base.with_user(&name, role),
        None => base,
    })
}

/// A request's access, or a one-shot token's when `?token=` gives more, as in Moonraker. A
/// token that isn't one is ignored, as in Moonraker: the request keeps its own rights.
fn with_oneshot(app: &App, access: crate::auth::Access, query: Option<&str>) -> crate::auth::Access {
    let token = form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .filter(|(k, _)| k == "token")
        .last()
        .map(|(_, v)| v.into_owned());
    let Some(granted) = token.and_then(|t| app.auth.use_oneshot(t.trim(), &access.client)) else { return access };
    if granted.role > access.role { granted } else { access }
}

/// A request's access with the user a trusted proxy logged in, if it names one. A user that
/// `orrery.toml` gives no role is an error, as for a password login.
fn with_proxy_user(
    app: &App,
    peer: SocketAddr,
    headers: &HeaderMap,
    access: crate::auth::Access,
) -> Result<crate::auth::Access, ApiError> {
    let Some(name) = app.auth.proxy_user(peer.ip(), headers) else { return Ok(access) };
    crate::users::check_name(&name).map_err(|e| ApiError::new(403, format!("The proxy's user name won't do: {e}")))?;
    let role = app.users.role_of(&name)?;
    let access = access.with_proxy_user(&name, role);
    if app.auth.first_time(format!("proxy-user {name}")) {
        tracing::info!(target: "orrery::auth", "Proxy user {name} came in, as {}", access.requester());
    }
    Ok(access)
}

/// A request's access without its token.
fn base_access(app: &App, peer: SocketAddr, headers: &HeaderMap) -> Result<crate::auth::Access, ApiError> {
    let mut access = match headers.get("x-api-key").and_then(|v| v.to_str().ok()).filter(|k| !k.trim().is_empty()) {
        Some(key) => app.keys.lookup(key.trim()).ok_or_else(|| ApiError::new(401, "Invalid API Key"))?,
        None => network_access(app, peer, headers),
    };
    access.client = app.auth.client_address(peer.ip(), headers).to_string();
    Ok(access)
}

/// The user of a request's access token, and their role. The token can come as Moonraker
/// takes it: `Authorization: Bearer`, `X-Access-Token`, or `?access_token=`.
fn token_user(
    app: &App,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<Option<(String, crate::auth::Role)>, ApiError> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim);
    let token = header("authorization")
        // Another kind of Authorization, such as a proxy's Basic, isn't orrery's.
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::to_owned)
        .or_else(|| header("x-access-token").map(str::to_owned))
        .or_else(|| {
            form_urlencoded::parse(query.unwrap_or_default().as_bytes())
                .filter(|(k, _)| k == "access_token")
                .last()
                .map(|(_, v)| v.into_owned())
        });
    let Some(token) = token.filter(|t| !t.trim().is_empty()) else { return Ok(None) };
    let name = app.users.check_token(token.trim(), crate::users::TokenType::Access, true)?;
    let role = app.users.role_of(&name)?;
    Ok(Some((name, role)))
}

/// No rights, for a request whose key isn't one, with the client named for the log.
pub fn refused_access(app: &App, peer: SocketAddr, headers: &HeaderMap) -> crate::auth::Access {
    crate::auth::Access {
        client: app.auth.client_address(peer.ip(), headers).to_string(),
        ..crate::auth::Access::none("a wrong API key")
    }
}

fn network_access(app: &App, peer: SocketAddr, headers: &HeaderMap) -> crate::auth::Access {
    let client = app.auth.client_address(peer.ip(), headers);
    let origin_ok = crate::auth::origin_allowed(headers, &app.cors);
    if !origin_ok && let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        app.auth.log_once(format!("origin {origin}"), || {
            format!("A request from a page at {origin} gets no rights from its network: the origin isn't the printer's own address or in cors_domains")
        });
    }
    app.auth.network_access(client, origin_ok)
}

/// Where a connection comes from, for the log: the client's address, the proxy's address when a
/// reverse proxy such as nginx or caddy forwarded it, and the client's `User-Agent`. This helps
/// tell apart clients that never call `server.connection.identify`.
/// Who a connection is, for its log line: the client's address as orrery judged it, and the
/// proxy it came through when a trusted proxy passed that address on.
fn describe_peer(peer: SocketAddr, client: std::net::IpAddr, headers: &HeaderMap) -> String {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim).filter(|v| !v.is_empty());
    let mut from = if client == peer.ip().to_canonical() { peer.to_string() } else { format!("{client} (via {peer})") };
    if let Some(agent) = header("user-agent") {
        from.push_str(&format!(", User Agent: {agent}"));
    }
    from
}

const OUTGOING_QUEUE_CAPACITY: usize = 1024;

async fn serve_socket(
    app: Arc<App>,
    socket: WebSocket,
    from: String,
    access: crate::auth::Access,
    user: Option<(String, crate::auth::Role)>,
) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<String>(OUTGOING_QUEUE_CAPACITY);
    let conn = app.add_client(tx.clone(), crate::server::Peer::default(), access);
    if let Some((name, role)) = user {
        app.set_client_user(conn, &name, role);
    }
    let described = app.client_access(conn).describe();
    let opened = Instant::now();
    tracing::info!("Websocket Opened: ID: {conn}, From: {from}, Access: {described}");
    let mut shutdown = app.shutdown.subscribe();
    let writer = tokio::spawn(async move {
        while let Some(text) = rx.recv().await {
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    });
    loop {
        let msg = tokio::select! {
            biased;
            _ = shutdown.wait_for(|&s| s) => break,
            next = stream.next() => match next {
                Some(Ok(msg)) => msg,
                _ => break,
            },
        };
        let text = match msg {
            Message::Text(t) => t.to_string(),
            Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
            Message::Close(_) => break,
            _ => continue,
        };
        if app.take_reply(&text, conn) {
            continue;
        }
        // Requests run side by side, as in Moonraker: a slow one doesn't hold up the rest.
        let app = app.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            if let Some(reply) = app.dispatch_jsonrpc(&text, Some(conn)).await {
                let _ = tx.send(reply).await;
            }
        });
    }
    let name = app.client_name(conn);
    app.remove_client(conn);
    drop(tx);
    let mut writer = writer;
    if tokio::time::timeout(std::time::Duration::from_millis(200), &mut writer).await.is_err() {
        writer.abort();
    }
    tracing::info!("Websocket Closed: ID: {conn}, {}", crate::server::describe_close(name, opened));
}

pub fn error_response(status: u16, message: &str) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = json!({"error": {"code": status, "message": message}});
    (code, [(header::CONTENT_TYPE, "application/json; charset=UTF-8")], body.to_string()).into_response()
}

async fn http_request(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    uri: Uri,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let access = match request_access(&app, peer, &headers, query.as_deref()) {
        Ok(a) => a,
        Err(e) => {
            let access = refused_access(&app, peer, &headers);
            app.auth.log_refusal(&access, &format!("{method} {}", uri.path()), &e);
            return error_response(e.status, &e.message);
        }
    };
    // OctoPrint's file paths carry the file in the path, as Moonraker's pattern
    // `/api/files/moonraker/(?P<relative_path>.+)` does.
    let octoprint_file = uri
        .path()
        .strip_prefix(crate::octoprint::FILES_PREFIX)
        .filter(|rest| !rest.is_empty() && app.octoprint.is_some())
        .map(|rest| percent_encoding::percent_decode_str(rest).decode_utf8_lossy().into_owned());
    let found = match &octoprint_file {
        Some(_) => app.find_path(crate::octoprint::FILES_ENDPOINT).await,
        None => app.find_path(uri.path()).await,
    };
    let Some(endpoint) = found.filter(|e| e.http) else {
        if let Some(rest) = uri.path().strip_prefix("/server/files/") {
            let kind = if method == Method::DELETE { RequestType::Delete } else { RequestType::Get };
            let rest = percent_encoding::percent_decode_str(rest).decode_utf8_lossy().into_owned();
            let path = format!("/server/files/{rest}");
            if let Err(e) = crate::auth::authorize(&app, &access, &path, kind, &Args::default()) {
                app.auth.log_refusal(&access, &format!("{method} {}", uri.path()), &e);
                return error_response(e.status, &e.message);
            }
        }
        if let Some(mut resp) = crate::files::http::file_request(&app, &method, uri.path(), uri.query(), &headers).await
        {
            resp.extensions_mut().insert(EndpointLabel("/server/files/*".to_owned()));
            if method == Method::DELETE
                && let Some(rest) = uri.path().strip_prefix("/server/files/")
            {
                let rest = percent_encoding::percent_decode_str(rest).decode_utf8_lossy().into_owned();
                let args = Args([("path".to_owned(), json!(rest))].into_iter().collect());
                let failed = format!("status {}", resp.status().as_u16());
                let outcome = if resp.status().is_success() { Ok(()) } else { Err(failed.as_str()) };
                crate::auth::audit(
                    &app,
                    &access,
                    &format!("/server/files/{rest}"),
                    RequestType::Delete,
                    &args,
                    outcome,
                );
            }
            return resp;
        }
        return error_response(404, "Not Found");
    };
    let Some(kind) = RequestType::from_http(method.as_str()).filter(|k| endpoint.types.contains(k)) else {
        return error_response(405, "Method Not Allowed");
    };
    let pairs: Vec<(String, String)> = form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let mut args = if endpoint.object_parser { object_args(&pairs) } else { default_args(&pairs) };
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.trim().starts_with("application/json"));
    if is_json && !body.is_empty() {
        match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(obj)) => args.extend(obj),
            Ok(_) => return error_response(400, "JSON body must be an object"),
            Err(e) => return error_response(400, &format!("Invalid JSON body: {e}")),
        }
    }
    if let Some(file) = octoprint_file {
        args.insert("relative_path".into(), json!(file));
    }
    let args = Args(args);
    if let Err(e) = crate::auth::authorize(&app, &access, &endpoint.endpoint, kind, &args) {
        app.auth.log_refusal(&access, &format!("{method} {}", uri.path()), &e);
        return error_response(e.status, &e.message);
    }
    let audit = (kind != RequestType::Get).then(|| (args.clone(), access.clone()));
    let req =
        Request { endpoint: endpoint.endpoint.clone(), kind, args, transport: Transport::Http, conn: None, access };
    let result = endpoint.answer(app.clone(), req).await;
    if let Some((args, access)) = audit {
        let outcome = result.as_ref().map(|_| ()).map_err(|e| e.message.as_str());
        crate::auth::audit(&app, &access, &endpoint.endpoint, kind, &args, outcome);
    }
    let mut resp = match result {
        // As Moonraker's `wrap_result=False`: nothing is 204, and the rest is sent as it is.
        Ok(Answer::Value(Value::Null)) if endpoint.bare => StatusCode::NO_CONTENT.into_response(),
        Ok(Answer::Value(result)) if endpoint.bare => {
            ([(header::CONTENT_TYPE, "application/json; charset=UTF-8")], result.to_string()).into_response()
        }
        Ok(answer) => {
            ([(header::CONTENT_TYPE, "application/json; charset=UTF-8")], result_body(answer)).into_response()
        }
        Err(ApiError { status, message, .. }) => error_response(status, &message),
    };
    resp.extensions_mut().insert(EndpointLabel(endpoint.endpoint.clone()));
    resp
}

/// The body of a successful HTTP answer: `{"result": ...}`.
pub(crate) fn result_body(answer: Answer) -> String {
    match answer {
        Answer::Value(result) => wrap_result(result).to_string(),
        Answer::Json(text) => format!(r#"{{"result":{text}}}"#),
    }
}

/// `{"result": result}`, with `result` moved in: `json!` would copy it, and a listing's answer
/// can be a megabyte of values.
pub(crate) fn wrap_result(result: Value) -> Value {
    let mut body = Map::new();
    body.insert("result".into(), result);
    Value::Object(body)
}

/// Query args as strings, with Moonraker's `name:type` hints (`int`, `float`, `bool`, `json`).
fn default_args(pairs: &[(String, String)]) -> Map<String, Value> {
    let mut args = Map::new();
    for (key, value) in pairs {
        // As in Moonraker, a hint is always stripped from the name, and a value that doesn't
        // convert (or has an unknown hint) stays a string.
        let Some((name, hint)) = key.rsplit_once(':') else {
            args.insert(key.clone(), json!(value));
            continue;
        };
        let converted = match hint {
            "int" => value.parse::<i64>().map(Value::from).ok(),
            "float" => value.parse::<f64>().ok().map(Value::from),
            "bool" => Some(Value::Bool(value.eq_ignore_ascii_case("true"))),
            "json" => serde_json::from_str(value).ok(),
            _ => None,
        };
        args.insert(name.to_owned(), converted.unwrap_or_else(|| json!(value)));
    }
    args
}

/// Query args for Klippy's `objects/*` endpoints: `print_stats=state,filename&webhooks` becomes
/// `{"objects": {"print_stats": ["state", "filename"], "webhooks": null}}`.
fn object_args(pairs: &[(String, String)]) -> Map<String, Value> {
    let objects: Map<String, Value> = pairs
        .iter()
        .map(|(k, v)| {
            let fields = if v.is_empty() { Value::Null } else { json!(v.split(',').collect::<Vec<_>>()) };
            (k.clone(), fields)
        })
        .collect();
    let mut args = Map::new();
    args.insert("objects".into(), Value::Object(objects));
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_hints() {
        let pairs = vec![
            ("a:int".to_owned(), "5".to_owned()),
            ("b".to_owned(), "x".to_owned()),
            ("c:json".to_owned(), "[1]".to_owned()),
        ];
        let args = default_args(&pairs);
        assert_eq!(args["a"], json!(5));
        assert_eq!(args["b"], json!("x"));
        assert_eq!(args["c"], json!([1]));
    }

    #[test]
    fn objects() {
        let pairs =
            vec![("print_stats".to_owned(), "state,filename".to_owned()), ("webhooks".to_owned(), String::new())];
        assert_eq!(object_args(&pairs)["objects"], json!({"print_stats": ["state", "filename"], "webhooks": null}));
    }

    #[test]
    fn peers() {
        let peer: SocketAddr = "127.0.0.1:59894".parse().unwrap();
        let local = peer.ip();
        let mut headers = HeaderMap::new();
        assert_eq!(describe_peer(peer, local, &headers), "127.0.0.1:59894");
        headers.insert("x-forwarded-for", "192.168.1.199, 10.0.0.1".parse().unwrap());
        headers.insert("user-agent", "HomeAssistant/2026.11 aiohttp/3.12".parse().unwrap());
        // From a trusted proxy, the address it added counts.
        let client = "10.0.0.1".parse().unwrap();
        assert_eq!(
            describe_peer(peer, client, &headers),
            "10.0.0.1 (via 127.0.0.1:59894), User Agent: HomeAssistant/2026.11 aiohttp/3.12"
        );
        // From anyone else, the headers are ignored, and so the log doesn't repeat them.
        assert_eq!(
            describe_peer(peer, local, &headers),
            "127.0.0.1:59894, User Agent: HomeAssistant/2026.11 aiohttp/3.12"
        );
    }

    #[tokio::test]
    async fn graceful_shutdown_closes_open_websockets() {
        use crate::config::Config;
        use crate::server::Paths;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("moonraker.conf"),
            log_file: None,
            database: None,
        };
        let app = App::new(Config::parse("[server]\n").unwrap(), paths).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = router(app.clone()).into_make_service_with_connect_info::<SocketAddr>();
        let shutdown_app = app.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, service)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_app.shutdown.subscribe().wait_for(|&s| s).await;
                })
                .await
                .unwrap();
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /websocket HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        client.write_all(req.as_bytes()).await.unwrap();
        let mut buf = [0u8; 512];
        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(resp.starts_with("HTTP/1.1 101"), "{resp}");

        let _ = app.shutdown.send(true);
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .expect("server should shut down promptly with an open websocket")
            .unwrap();
    }

    #[test]
    fn token_user_falls_back_past_non_bearer_authorization() {
        use crate::config::Config;
        use crate::server::Paths;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("moonraker.conf"),
            log_file: None,
            database: None,
        };
        let mut config = Config::parse("[server]\n").unwrap();
        config.parse_toml("[authorization.users]\nadmin = [\"alice\"]\n", std::path::Path::new("orrery.toml")).unwrap();
        let app = App::new(config, paths).unwrap();
        let user: crate::users::User =
            serde_json::from_value(json!({"username": "alice", "source": "local", "created_on": 0.0})).unwrap();
        app.users.store(&app.database, user).unwrap();
        let access_token = app.users.log_in(&app.database, "alice").unwrap().token;

        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Basic dXNlcjpwYXNz".parse().unwrap());
        headers.insert("x-access-token", access_token.parse().unwrap());
        let (name, role) = token_user(&app, &headers, None).unwrap().unwrap();
        assert_eq!((name.as_str(), role), ("alice", crate::auth::Role::Admin));

        headers.remove("x-access-token");
        let query = format!("access_token={access_token}");
        let (name, role) = token_user(&app, &headers, Some(&query)).unwrap().unwrap();
        assert_eq!((name.as_str(), role), ("alice", crate::auth::Role::Admin));
    }

    #[tokio::test]
    async fn http_request_rejects_invalid_or_non_object_json_body() {
        use crate::config::Config;
        use crate::server::Paths;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("moonraker.conf"),
            log_file: None,
            database: None,
        };
        let app =
            App::new(Config::parse("[server]\n[authorization]\ntrusted_clients: 127.0.0.1\n").unwrap(), paths).unwrap();
        let peer = SocketAddr::from(([127, 0, 0, 1], 12345));
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());

        let call = |body: &'static str| {
            http_request(
                State(app.clone()),
                ConnectInfo(peer),
                Method::POST,
                "/server/restart".parse().unwrap(),
                RawQuery(None),
                headers.clone(),
                Bytes::from_static(body.as_bytes()),
            )
        };

        assert_eq!(call("{not json").await.status(), StatusCode::BAD_REQUEST);
        assert_eq!(call("[1, 2]").await.status(), StatusCode::BAD_REQUEST);
        // Empty body with application/json remains valid.
        assert_eq!(call("").await.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn cors_sets_vary_origin_and_preflight_max_age() {
        use crate::config::Config;
        use crate::server::Paths;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("moonraker.conf"),
            log_file: None,
            database: None,
        };
        let app = App::new(
            Config::parse(
                "[server]\n[authorization]\ntrusted_clients: 127.0.0.1\ncors_domains:\n  http://fluidd.local\n",
            )
            .unwrap(),
            paths,
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = router(app).into_make_service_with_connect_info::<SocketAddr>();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, service).await;
        });

        let send = |req: String| async move {
            let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
            client.write_all(req.as_bytes()).await.unwrap();
            let mut resp = String::new();
            client.read_to_string(&mut resp).await.unwrap();
            resp
        };

        // Allowed preflight: Vary: Origin + Access-Control-Max-Age: 86400
        let preflight = send(format!(
            "OPTIONS /server/info HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://fluidd.local\r\n\
             Access-Control-Request-Method: GET\r\nConnection: close\r\n\r\n"
        ))
        .await;
        assert!(preflight.starts_with("HTTP/1.1 204"), "{preflight}");
        let lower = preflight.to_ascii_lowercase();
        assert!(lower.contains("vary: origin"), "{preflight}");
        assert!(lower.contains("access-control-max-age: 86400"), "{preflight}");

        // Disallowed origin still gets Vary: Origin
        let disallowed = send(format!(
            "GET /server/info HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://evil.local\r\nConnection: close\r\n\r\n"
        ))
        .await;
        assert!(disallowed.to_ascii_lowercase().contains("vary: origin"), "{disallowed}");

        server.abort();
    }

    #[tokio::test]
    async fn gzip_compression_rules() {
        use axum::routing::get;
        use flate2::read::GzDecoder;
        use std::io::Read as _;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let large_json = format!("{{\"items\":[{}]}}", vec!["\"gcode_line\""; 150].join(","));
        let small_json = r#"{"ok":true}"#;
        let large_text = "G1 X10 Y10\n".repeat(150);

        let app_router = Router::new()
            .route(
                "/large.json",
                get({
                    let body = large_json.clone();
                    move || {
                        let body = body.clone();
                        async move { ([(header::CONTENT_TYPE, "application/json; charset=UTF-8")], body) }
                    }
                }),
            )
            .route(
                "/small.json",
                get(move || async move { ([(header::CONTENT_TYPE, "application/json; charset=UTF-8")], small_json) }),
            )
            .route(
                "/large.txt",
                get({
                    let body = large_text.clone();
                    move || {
                        let body = body.clone();
                        async move { ([(header::CONTENT_TYPE, "text/plain"), (header::ETAG, "\"abc-1-2\"")], body) }
                    }
                }),
            )
            .route(
                "/stream.txt",
                get(|| async {
                    let data = vec![b'A'; 70 * 1024];
                    let stream = futures_util::stream::once(async move { Ok::<_, std::io::Error>(Bytes::from(data)) });
                    ([(header::CONTENT_TYPE, "text/plain")], Body::from_stream(stream))
                }),
            )
            .route("/image.png", get(|| async { ([(header::CONTENT_TYPE, "image/png")], vec![0u8; 2048]) }))
            .layer(axum::middleware::from_fn(compress_gzip));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app_router).await;
        });

        let fetch = |path: &str, accept_encoding: Option<&str>| {
            let path = path.to_owned();
            let ae = accept_encoding.map(str::to_owned);
            async move {
                let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
                let ae_line = ae.map_or_else(String::new, |v| format!("Accept-Encoding: {v}\r\n"));
                let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n{ae_line}Connection: close\r\n\r\n");
                client.write_all(req.as_bytes()).await.unwrap();
                let mut raw = Vec::new();
                client.read_to_end(&mut raw).await.unwrap();
                let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
                let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
                let body = raw[split + 4..].to_vec();
                (head, body)
            }
        };

        // 1. Large JSON with Accept-Encoding: gzip -> compressed & decompresses cleanly.
        let (head, body) = fetch("/large.json", Some("gzip, deflate")).await;
        assert!(head.contains("content-encoding: gzip"), "{head}");
        assert!(head.contains("vary: accept-encoding"), "{head}");
        let mut decoded = String::new();
        GzDecoder::new(&body[..]).read_to_string(&mut decoded).unwrap();
        assert_eq!(decoded, large_json);

        // 2. Large text/plain with ETag -> compressed and ETag weakened to W/"...".
        let (head, body) = fetch("/large.txt", Some("gzip")).await;
        assert!(head.contains("content-encoding: gzip"), "{head}");
        assert!(head.contains("etag: w/\"abc-1-2\""), "{head}");
        let mut decoded = String::new();
        GzDecoder::new(&body[..]).read_to_string(&mut decoded).unwrap();
        assert_eq!(decoded, large_text);

        // 3. Small JSON <= 1 KB -> not compressed.
        let (head, body) = fetch("/small.json", Some("gzip")).await;
        assert!(!head.contains("content-encoding: gzip"), "{head}");
        assert_eq!(body, small_json.as_bytes());

        // 4. Without Accept-Encoding: gzip (or q=0) -> Vary: Accept-Encoding set, not compressed.
        let (head, body) = fetch("/large.json", Some("gzip;q=0")).await;
        assert!(!head.contains("content-encoding: gzip"), "{head}");
        assert!(head.contains("vary: accept-encoding"), "{head}");
        assert_eq!(body, large_json.as_bytes());

        // 5. Streaming body -> never buffered/compressed.
        let (head, _) = fetch("/stream.txt", Some("gzip")).await;
        assert!(!head.contains("content-encoding: gzip"), "{head}");

        // 6. Non-compressible content-type -> not compressed.
        let (head, body) = fetch("/image.png", Some("gzip")).await;
        assert!(!head.contains("content-encoding: gzip"), "{head}");
        assert_eq!(body.len(), 2048);

        server.abort();
    }
}
