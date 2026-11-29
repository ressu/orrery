//! JSON-RPC clients (websocket and unix socket) and an HTTP client for the server under test.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use orrery_proto::jsonrpc::{ErrorObject, Incoming, Request};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

/// What a call returned: `Ok(result)` or the error object.
pub type Outcome = Result<Value, ErrorObject>;

const CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// A notification as received.
#[derive(Debug, Clone)]
pub struct Received {
    pub method: String,
    pub params: Value,
}

#[derive(Default)]
struct Inbox {
    pending: HashMap<u64, oneshot::Sender<Outcome>>,
    /// Raw text frames that weren't a response to a pending call (for `raw_ws` steps).
    raw: Vec<Value>,
    notifications: Vec<Received>,
    /// Replies by method name for calls the server sends this client, when it acts as an agent.
    replies: Option<Map<String, Value>>,
}

/// A JSON-RPC connection: the websocket at `/websocket`, or the unix socket.
pub struct RpcClient {
    out: mpsc::UnboundedSender<String>,
    inbox: Arc<Mutex<Inbox>>,
    arrived: Arc<Notify>,
    next_id: Mutex<u64>,
    /// The reader and writer tasks, stopped when the client is dropped so the connection closes.
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl RpcClient {
    pub async fn connect(url: &str) -> Result<Self> {
        let (stream, _) =
            tokio_tungstenite::connect_async(url).await.with_context(|| format!("connecting to {url}"))?;
        let (mut sink, mut source) = stream.split();
        let (out, mut out_rx) = mpsc::unbounded_channel::<String>();
        let writer = tokio::spawn(async move {
            while let Some(text) = out_rx.recv().await {
                if sink.send(Message::text(text)).await.is_err() {
                    break;
                }
            }
        });
        let mut client = Self::new(out.clone());
        let (inbox, arrived) = (client.inbox.clone(), client.arrived.clone());
        let reader = tokio::spawn(async move {
            while let Some(Ok(msg)) = source.next().await {
                let Message::Text(text) = msg else { continue };
                receive(&inbox, &arrived, &out, &text);
            }
        });
        client.tasks = vec![writer, reader];
        Ok(client)
    }

    /// Connects to the unix socket. Messages end with ETX (`0x03`) in both directions.
    pub async fn connect_unix(path: &std::path::Path) -> Result<Self> {
        let stream = UnixStream::connect(path).await.with_context(|| format!("connecting to {}", path.display()))?;
        let (reader, mut writer) = stream.into_split();
        let (out, mut out_rx) = mpsc::unbounded_channel::<String>();
        let writer = tokio::spawn(async move {
            while let Some(text) = out_rx.recv().await {
                let mut data = text.into_bytes();
                data.push(0x03);
                if writer.write_all(&data).await.is_err() {
                    break;
                }
            }
        });
        let mut client = Self::new(out.clone());
        let (inbox, arrived) = (client.inbox.clone(), client.arrived.clone());
        let reader = tokio::spawn(async move {
            let mut reader = BufReader::new(reader);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(0x03, &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                if buf.pop() != Some(0x03) {
                    break;
                }
                receive(&inbox, &arrived, &out, &String::from_utf8_lossy(&buf));
            }
        });
        client.tasks = vec![writer, reader];
        Ok(client)
    }

    fn new(out: mpsc::UnboundedSender<String>) -> Self {
        Self {
            out,
            inbox: Arc::new(Mutex::new(Inbox::default())),
            arrived: Arc::new(Notify::new()),
            next_id: Mutex::new(0),
            tasks: Vec::new(),
        }
    }

    pub async fn call(&self, method: &str, params: Option<Value>) -> Result<Outcome> {
        let id = {
            let mut next = self.next_id.lock().unwrap();
            *next += 1;
            *next
        };
        let (tx, rx) = oneshot::channel();
        self.inbox.lock().unwrap().pending.insert(id, tx);
        let req = Request::new(method, params, Some(json!(id)));
        self.out.send(serde_json::to_string(&req)?).context("connection closed")?;
        match tokio::time::timeout(CALL_TIMEOUT, rx).await {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(_)) => bail!("connection closed before {method} returned"),
            Err(_) => bail!("{method}: no response within {CALL_TIMEOUT:?}"),
        }
    }

    /// Calls `method` and returns its result. Panics if the call fails or returns an error: for
    /// tests that expect it to succeed.
    pub async fn call_ok(&self, method: &str, params: Option<Value>) -> Value {
        match self.call(method, params).await {
            Ok(Ok(result)) => result,
            Ok(Err(e)) => panic!("{method} returned error {}: {}", e.code, e.message),
            Err(e) => panic!("{method}: {e:#}"),
        }
    }

    /// Sends a raw text frame and returns the next message that isn't a notification or a reply
    /// to another call.
    pub async fn raw(&self, text: &str, timeout: Duration) -> Result<Value> {
        self.inbox.lock().unwrap().raw.clear();
        self.out.send(text.to_owned()).context("connection closed")?;
        let deadline = Instant::now() + timeout;
        loop {
            let notified = self.arrived.notified();
            if let Some(v) = self.inbox.lock().unwrap().raw.first().cloned() {
                return Ok(v);
            }
            if tokio::time::timeout_at(deadline.into(), notified).await.is_err() {
                bail!("no reply to raw frame within {timeout:?}");
            }
        }
    }

    /// Buffered notifications, oldest first, without removing them.
    pub fn notifications(&self) -> Vec<Received> {
        self.inbox.lock().unwrap().notifications.clone()
    }

    /// Waits until a notification satisfies `pred`, and removes it and everything before it, so
    /// the next wait only sees later notifications.
    pub async fn wait_notification(&self, timeout: Duration, pred: impl Fn(&Received) -> bool) -> Option<Received> {
        let deadline = Instant::now() + timeout;
        loop {
            let notified = self.arrived.notified();
            {
                let mut inbox = self.inbox.lock().unwrap();
                if let Some(pos) = inbox.notifications.iter().position(&pred) {
                    let found = inbox.notifications[pos].clone();
                    inbox.notifications.drain(..=pos);
                    return Some(found);
                }
            }
            if tokio::time::timeout_at(deadline.into(), notified).await.is_err() {
                return None;
            }
        }
    }

    /// Waits up to `within` for a `method` notification whose params match `matches` (any,
    /// when `None`), as [`wait_notification`](Self::wait_notification) does, and returns it.
    /// The error names the `method` notifications that did come.
    pub async fn find_notification(&self, method: &str, matches: Option<&Value>, within: Duration) -> Result<Received> {
        let matching = |r: &Received| {
            r.method == method && matches.is_none_or(|m| crate::matcher::mismatches(m, &r.params).is_empty())
        };
        if let Some(found) = self.wait_notification(within, matching).await {
            return Ok(found);
        }
        let seen: Vec<String> = self
            .notifications()
            .iter()
            .filter(|r| r.method == method)
            .map(|r| crate::matcher::short(&r.params))
            .collect();
        let seen = if seen.is_empty() { "none".to_owned() } else { seen.join(", ") };
        let wanted = matches.map(|m| format!(" matching {}", crate::matcher::short(m))).unwrap_or_default();
        bail!("no {method}{wanted} within {within:?} (got {seen})")
    }

    /// Fails if a `method` notification whose params match `matches` (any, when `None`) comes
    /// within `within`.
    pub async fn find_no_notification(&self, method: &str, matches: Option<&Value>, within: Duration) -> Result<()> {
        let matching = |r: &Received| {
            r.method == method && matches.is_none_or(|m| crate::matcher::mismatches(m, &r.params).is_empty())
        };
        match self.wait_notification(within, matching).await {
            Some(r) => bail!("unexpected {method}: {}", crate::matcher::short(&r.params)),
            None => Ok(()),
        }
    }

    /// As [`find_notification`](Self::find_notification), with `matches` required; panics if
    /// none comes.
    pub async fn expect_notification(&self, method: &str, matches: Value, within: Duration) -> Received {
        self.find_notification(method, Some(&matches), within).await.unwrap_or_else(|e| panic!("{e:#}"))
    }

    /// Panics if a `method` notification whose params match `matches` (any, when `null`) comes
    /// within `within`.
    pub async fn expect_no_notification(&self, method: &str, matches: Value, within: Duration) {
        let matches = (!matches.is_null()).then_some(&matches);
        self.find_no_notification(method, matches, within).await.unwrap_or_else(|e| panic!("{e:#}"));
    }

    /// Makes this connection a test agent named `name`: it identifies as an agent, and answers
    /// the calls the server relays to it with `replies`, as [`set_replies`](Self::set_replies)
    /// says.
    pub async fn identify_as_agent(&self, name: &str, replies: Map<String, Value>) -> Result<()> {
        self.set_replies(replies);
        match self.call("server.connection.identify", Some(agent_identify(name))).await? {
            Ok(_) => Ok(()),
            Err(e) => bail!("the test agent couldn't identify: {}", e.message),
        }
    }

    /// Answers calls from the server with these replies, by method name.
    pub fn set_replies(&self, replies: Map<String, Value>) {
        self.inbox.lock().unwrap().replies = Some(replies);
    }

    pub fn drain(&self) {
        self.inbox.lock().unwrap().notifications.clear();
    }
}

/// Files an incoming message: a reply to a pending call, a notification, or a raw message. A
/// call from the server (a method with an id) is filed like a notification, and answered when
/// the client has replies set.
fn receive(inbox: &Mutex<Inbox>, arrived: &Notify, out: &mpsc::UnboundedSender<String>, text: &str) {
    let Ok(value) = serde_json::from_str::<Value>(text) else { return };
    let mut inbox = inbox.lock().unwrap();
    if let (Some(method), Some(id), Some(replies)) =
        (value.get("method").and_then(Value::as_str), value.get("id"), inbox.replies.as_ref())
    {
        let mut reply = match replies.get(method) {
            Some(Value::Object(r)) => Value::Object(r.clone()),
            _ => json!({"error": {"code": -32601, "message": format!("Method not found: {method}")}}),
        };
        reply["jsonrpc"] = json!("2.0");
        reply["id"] = id.clone();
        let _ = out.send(reply.to_string());
    }
    match Incoming::from_value(value.clone()) {
        Some(Incoming::Notification { method, params }) => {
            inbox.notifications.push(Received { method, params });
        }
        Some(Incoming::Response { id, outcome }) => match id.as_u64().and_then(|id| inbox.pending.remove(&id)) {
            Some(tx) => {
                let _ = tx.send(outcome);
            }
            None => inbox.raw.push(value),
        },
        None => inbox.raw.push(value),
    }
    drop(inbox);
    arrived.notify_waiters();
}

#[derive(Debug, Clone, Deserialize)]
pub struct Route {
    pub verb: String,
    pub path: Option<String>,
}

/// A downloaded file, as [`HttpClient::download`] returns it.
pub struct Download {
    pub status: u16,
    pub content_type: String,
    /// The plain file name in `Content-Disposition`.
    pub filename: Option<String>,
    pub body: Vec<u8>,
}

/// Sends JSON-RPC-style calls as HTTP requests, using the route table dumped from the reference.
pub struct HttpClient {
    base: String,
    routes: HashMap<String, Route>,
    client: reqwest::Client,
}

impl HttpClient {
    pub fn new(base: String, routes: HashMap<String, Route>) -> Self {
        Self { base, routes, client: crate::http_client() }
    }

    /// Resolves a method to its HTTP verb and path. Methods Klippy provides aren't in the table;
    /// Moonraker serves them at `/printer/<path>` for both GET and POST.
    pub fn route(&self, method: &str) -> Result<(String, String)> {
        match self.routes.get(method) {
            Some(Route { verb, path: Some(path) }) => Ok((verb.clone(), path.clone())),
            Some(Route { path: None, .. }) => bail!("{method} is websocket-only"),
            None if method.starts_with("printer.") => Ok(("POST".into(), format!("/{}", method.replace('.', "/")))),
            None => bail!("{method} isn't in conformance/http_routes.json"),
        }
    }

    pub async fn call(&self, method: &str, params: Option<&Value>) -> Result<Outcome> {
        let (verb, path) = self.route(method)?;
        self.call_route(method, &verb, &path, params).await
    }

    /// Sends `params` to `verb` and `path` as a call to `method` would: as the query of a GET
    /// or DELETE, and as the JSON body otherwise.
    pub async fn call_route(&self, method: &str, verb: &str, path: &str, params: Option<&Value>) -> Result<Outcome> {
        let params = params.cloned().unwrap_or_else(|| json!({}));
        let Value::Object(params) = params else { bail!("{method}: HTTP needs object params") };
        let url = format!("{}{path}", self.base);
        let req = match verb {
            "GET" | "DELETE" => {
                let query = scalar_query(method, &params)?;
                let builder = if verb == "GET" { self.client.get(url) } else { self.client.delete(url) };
                builder.query(&query)
            }
            _ => self.client.post(url).json(&params),
        };
        self.send(req).await
    }

    /// Sends an explicit request (`http:` override in a case).
    pub async fn request(
        &self,
        verb: &str,
        path: &str,
        query: Option<&str>,
        body: Option<&Value>,
        headers: &[(String, String)],
    ) -> Result<Outcome> {
        let mut url = format!("{}{path}", self.base);
        if let Some(q) = query {
            url.push('?');
            url.push_str(q);
        }
        let verb = reqwest::Method::from_bytes(verb.as_bytes()).context("bad HTTP verb")?;
        let mut req = self.client.request(verb, url);
        for (name, value) in headers {
            req = req.header(name.as_str(), value.as_str());
        }
        if let Some(body) = body {
            req = req.json(body);
        }
        self.send(req).await
    }

    /// Uploads a file the way frontends do: multipart form data with a `file` part, to `path`,
    /// such as `/server/files/upload`.
    pub async fn upload(&self, path: &str, name: &str, content: Vec<u8>, form: &Map<String, Value>) -> Result<Outcome> {
        let mut multipart = reqwest::multipart::Form::new();
        for (k, v) in form {
            let text = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            multipart = multipart.text(k.clone(), text);
        }
        let part =
            reqwest::multipart::Part::bytes(content).file_name(name.to_owned()).mime_str("application/octet-stream")?;
        multipart = multipart.part("file", part);
        let url = format!("{}{path}", self.base);
        self.send(self.client.post(url).multipart(multipart)).await
    }

    /// Downloads a file. Returns the status, the `Content-Type` header, the file name in `Content-Disposition`,
    /// and the body.
    pub async fn download(&self, path: &str, headers: &[(String, String)]) -> Result<Download> {
        let url = format!("{}/server/files/{path}", self.base);
        let mut req = self.client.get(url).timeout(CALL_TIMEOUT);
        for (name, value) in headers {
            req = req.header(name, value);
        }
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        // `attachment; filename="cube.gcode"; filename*=UTF-8''cube.gcode`: the plain name.
        let filename = resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.split(';').find_map(|p| p.trim().strip_prefix("filename=")))
            .map(|n| n.trim_matches('"').to_owned());
        Ok(Download { status, content_type, filename, body: resp.bytes().await?.to_vec() })
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<Outcome> {
        let resp = req.timeout(CALL_TIMEOUT).send().await?;
        let status = resp.status();
        // An answer with no body, such as a 204, is `null`.
        let bytes = resp.bytes().await?;
        let body: Value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).context("response isn't JSON")?
        };
        if status.is_success() {
            return Ok(Ok(body.get("result").cloned().unwrap_or(body)));
        }
        // Moonraker: {"error": {"code": <status>, "message": ..., "traceback": ...}}
        let err = body.get("error").and_then(Value::as_object).cloned().unwrap_or_default();
        Ok(Err(ErrorObject {
            code: err.get("code").and_then(Value::as_i64).unwrap_or(status.as_u16() as i64),
            message: err.get("message").and_then(Value::as_str).unwrap_or_default().to_owned(),
            data: None,
        }))
    }
}

/// Query args for GET and DELETE. Moonraker parses them from strings, so only scalars work; a
/// case with structured params must use `http:` to spell out the request.
fn scalar_query(method: &str, params: &Map<String, Value>) -> Result<Vec<(String, String)>> {
    params
        .iter()
        .map(|(k, v)| {
            let s = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
                Value::Null => String::new(),
                _ => bail!("{method}: param {k:?} isn't a scalar; give the step an `http:` request"),
            };
            Ok((k.clone(), s))
        })
        .collect()
}

/// One HTTP request, from [`HttpClient::get`] or [`HttpClient::post`].
pub struct HttpRequest<'a> {
    http: &'a HttpClient,
    verb: &'static str,
    path: String,
    query: Option<String>,
    body: Option<Value>,
    headers: Vec<(String, String)>,
}

impl HttpRequest<'_> {
    /// The query string, such as `name=dash`.
    pub fn query(mut self, query: &str) -> Self {
        self.query = Some(query.to_owned());
        self
    }

    /// A JSON body.
    pub fn json(mut self, body: Value) -> Self {
        self.body = Some(body);
        self
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Sends the request. Panics if it can't be sent or the answer isn't JSON.
    pub async fn send(self) -> Outcome {
        let (verb, path) = (self.verb, self.path);
        self.http
            .request(verb, &path, self.query.as_deref(), self.body.as_ref(), &self.headers)
            .await
            .unwrap_or_else(|e| panic!("{verb} {path}: {e:#}"))
    }
}

impl HttpClient {
    pub fn get(&self, path: &str) -> HttpRequest<'_> {
        self.build("GET", path)
    }

    pub fn post(&self, path: &str) -> HttpRequest<'_> {
        self.build("POST", path)
    }

    fn build(&self, verb: &'static str, path: &str) -> HttpRequest<'_> {
        HttpRequest { http: self, verb, path: path.to_owned(), query: None, body: None, headers: Vec::new() }
    }
}

/// How a test talks to the server: the websocket, HTTP, or the unix socket,
/// `comms/moonraker.sock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Ws,
    Http,
    Unix,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ws => "ws",
            Self::Http => "http",
            Self::Unix => "unix",
        }
    }
}

/// The params of `server.connection.identify` for a test agent named `name`.
pub fn agent_identify(name: &str) -> Value {
    json!({"client_name": name, "version": "0.1", "type": "agent", "url": "https://example.invalid"})
}

/// A connection over one [`Transport`], which calls methods by name: over HTTP through the
/// route table.
pub enum Client {
    Ws(RpcClient),
    Http(HttpClient),
    Unix(RpcClient),
}

impl Client {
    /// The websocket or unix socket connection. Panics over HTTP, which has no notifications.
    pub fn rpc(&self) -> &RpcClient {
        match self {
            Self::Ws(c) | Self::Unix(c) => c,
            Self::Http(_) => panic!("HTTP has no notifications"),
        }
    }

    pub fn transport(&self) -> Transport {
        match self {
            Self::Ws(_) => Transport::Ws,
            Self::Http(_) => Transport::Http,
            Self::Unix(_) => Transport::Unix,
        }
    }

    /// Calls `method` with `params` (`null` for none). Panics if the call can't be made.
    pub async fn call(&self, method: &str, params: Value) -> Outcome {
        let params = (!params.is_null()).then_some(params);
        let outcome = match self {
            Self::Ws(c) | Self::Unix(c) => c.call(method, params).await,
            Self::Http(c) => c.call(method, params.as_ref()).await,
        };
        outcome.unwrap_or_else(|e| panic!("{method} over {:?}: {e:#}", self.transport()))
    }

    /// Calls `method`, but over HTTP sends the call to `verb` and `path`, for a method that
    /// isn't in the route table, such as an agent's. Panics if the call can't be made.
    pub async fn call_at(&self, method: &str, params: Value, verb: &str, path: &str) -> Outcome {
        match self {
            Self::Http(c) => {
                let params = (!params.is_null()).then_some(params);
                c.call_route(method, verb, path, params.as_ref())
                    .await
                    .unwrap_or_else(|e| panic!("{verb} {path}: {e:#}"))
            }
            _ => self.call(method, params).await,
        }
    }

    /// Calls `method` until its result matches `expected`, for up to `within`, and returns the
    /// result. For what the server does in the background, such as reading a file's metadata.
    /// Panics with the last differences if it never matches.
    pub async fn call_until(&self, method: &str, params: Value, expected: Value, within: Duration) -> Value {
        let deadline = Instant::now() + within;
        loop {
            let outcome = self.call(method, params.clone()).await;
            let problems = match &outcome {
                Ok(result) => crate::matcher::mismatches(&expected, result),
                Err(e) => vec![format!("error {}: {}", e.code, e.message)],
            };
            match outcome {
                Ok(result) if problems.is_empty() => return result,
                _ if Instant::now() > deadline => {
                    panic!("{method} didn't match within {within:?}:\n{}", problems.join("\n"))
                }
                _ => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }

    /// Calls `method` and returns its result. Panics if it returns an error.
    pub async fn call_ok(&self, method: &str, params: Value) -> Value {
        match self.call(method, params).await {
            Ok(result) => result,
            Err(e) => panic!("{method} over {:?} returned error {}: {}", self.transport(), e.code, e.message),
        }
    }
}

/// Panics unless `outcome` is the error `code`, with `message` when it's given.
#[track_caller]
pub fn assert_error(outcome: &Outcome, code: i64, message: Option<&str>) {
    match outcome {
        Ok(result) => panic!("expected error {code}, got the result {result}"),
        Err(e) => {
            assert_eq!(e.code, code, "error code, with the message {:?}", e.message);
            if let Some(message) = message {
                assert_eq!(e.message, message);
            }
        }
    }
}

/// Panics unless `outcome` is the error `code` with a message that matches the regular
/// expression `pattern`, such as `"^Invalid endpoint path"`.
#[track_caller]
pub fn assert_error_like(outcome: &Outcome, code: i64, pattern: &str) {
    assert_error(outcome, code, None);
    let message = &outcome.as_ref().unwrap_err().message;
    crate::matcher::assert_includes(&json!(message), json!(format!("$regex:{pattern}")));
}

/// Calls `call` until it returns the error `code`, for up to `within`, then checks that it did.
/// For what the server does a moment later, such as noticing that an agent disconnected.
pub async fn until_error<F: Future<Output = Outcome>>(call: impl Fn() -> F, code: i64, within: Duration) {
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
