//! The API on a unix socket, `<data>/comms/moonraker.sock`, after Moonraker's
//! `extensions.UnixSocketClient`. Every JSON-RPC method the websocket has works here too. Each
//! message is UTF-8 JSON followed by an ETX byte (`0x03`), in both directions, as on Klippy's
//! socket. Clients don't log in: the socket file's permissions decide who can connect.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

use crate::server::App;

const ETX: u8 = 0x03;

/// The longest message orrery reads, as in Moonraker. A longer one closes the connection.
const MAX_MESSAGE: usize = 20 * 1024 * 1024;

/// Messages that fail to decode in a row before orrery closes the connection, as in Moonraker.
const MAX_ERRORS: u32 = 10;

/// The socket file, removed when orrery stops.
pub struct UnixSocket {
    path: PathBuf,
}

impl Drop for UnixSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Opens the socket and accepts clients in the background. A socket file left by an earlier run
/// is replaced, but one that another program still listens on is left alone, with a warning.
pub async fn start(app: &Arc<App>, path: &Path) -> Result<Option<UnixSocket>> {
    tracing::info!("Creating Unix Domain Socket at '{}'", path.display());
    if path.exists() {
        if UnixStream::connect(path).await.is_ok() {
            app.add_warning(format!(
                "Another program is listening on '{}', so orrery's unix socket is off. \
                 Stop that program, or give orrery another socket with -u.",
                path.display()
            ));
            return Ok(None);
        }
        std::fs::remove_file(path).with_context(|| format!("removing the old socket {}", path.display()))?;
    }
    let listener = UnixListener::bind(path).with_context(|| format!("creating the unix socket {}", path.display()))?;
    // orrery's user and group may connect, whatever the umask. Other users than orrery's own
    // get only what a key or an agent table gives them, so an agent that runs as another user
    // can connect once that user is in orrery's group.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))
        .with_context(|| format!("making the unix socket {} orrery's own", path.display()))?;
    let app = app.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    tokio::spawn(serve(app.clone(), stream));
                }
                Err(e) => tracing::warn!("Unix socket accept failed: {e}"),
            }
        }
    });
    Ok(Some(UnixSocket { path: path.to_path_buf() }))
}

/// `tracing`'s macros need the level as a constant.
macro_rules! log_at {
    ($level:expr, $($arg:tt)+) => {
        if $level == tracing::Level::DEBUG { tracing::debug!($($arg)+) } else { tracing::info!($($arg)+) }
    };
}

const OUTGOING_QUEUE_CAPACITY: usize = 1024;

async fn serve(app: Arc<App>, stream: UnixStream) {
    let cred = stream.peer_cred().ok();
    let (reader, mut writer) = stream.into_split();
    let (tx, mut rx) = mpsc::channel::<String>(OUTGOING_QUEUE_CAPACITY);
    let uid = cred.map(|c| c.uid());
    let pid = cred.and_then(|c| c.pid());
    let access = crate::auth::Access {
        client: format!(
            "process {}, user {}",
            pid.map_or_else(|| "unknown".to_owned(), |p| p.to_string()),
            uid.map_or_else(|| "unknown".to_owned(), |u| u.to_string())
        ),
        ..app.auth.unix_access(uid)
    };
    let conn = app.add_client(
        tx.clone(),
        crate::server::Peer { unix: true, uid, pid: cred.and_then(|c| c.pid()).and_then(|p| u32::try_from(p).ok()) },
        access.clone(),
    );
    let opened = std::time::Instant::now();
    // An agent orrery started logs "Started agent" and "Agent connected" instead.
    let own_agent = pid.and_then(|p| u32::try_from(p).ok()).is_some_and(|p| app.agents.is_started_process(p));
    let level = if own_agent { tracing::Level::DEBUG } else { tracing::Level::INFO };
    log_at!(
        level,
        "Unix Socket Opened - Client ID: {conn}, Process ID: {}, User ID: {}, Group ID: {}, Access: {}",
        cred.and_then(|c| c.pid()).map_or("unknown".into(), |p| p.to_string()),
        cred.map_or("unknown".into(), |c| c.uid().to_string()),
        cred.map_or("unknown".into(), |c| c.gid().to_string()),
        access.describe(),
    );
    let write_task = tokio::spawn(async move {
        while let Some(text) = rx.recv().await {
            let mut data = text.into_bytes();
            data.push(ETX);
            if writer.write_all(&data).await.is_err() {
                break;
            }
        }
    });

    let reason = read_messages(&app, conn, BufReader::new(reader), tx).await;
    let name = app.client_name(conn);
    app.remove_client(conn);
    let mut write_task = write_task;
    if tokio::time::timeout(std::time::Duration::from_millis(200), &mut write_task).await.is_err() {
        write_task.abort();
    }
    log_at!(
        level,
        "Unix Socket Closed: ID: {conn}, Close Reason: {reason}, {}",
        crate::server::describe_close(name, opened)
    );
}

/// Reads messages until the client disconnects, and returns why the connection ended.
async fn read_messages(
    app: &Arc<App>,
    conn: crate::api::ConnId,
    mut reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    tx: mpsc::Sender<String>,
) -> &'static str {
    let mut errors_left = MAX_ERRORS;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let read = (&mut reader).take(MAX_MESSAGE as u64 + 1).read_until(ETX, &mut buf).await;
        match read {
            Ok(0) => return "Read Exit",
            Ok(_) => {}
            Err(_) => return "Read Error",
        }
        if buf.last() != Some(&ETX) {
            // The client closed mid-message, or the message is too long.
            return if buf.len() > MAX_MESSAGE { "Message Too Long" } else { "Read Exit" };
        }
        buf.pop();
        let Ok(text) = String::from_utf8(std::mem::take(&mut buf)) else {
            tracing::warn!("Unix socket {conn}: a message isn't valid UTF-8");
            errors_left -= 1;
            if errors_left == 0 {
                return "Too Many Errors";
            }
            continue;
        };
        errors_left = MAX_ERRORS;
        if app.take_reply(&text, conn) {
            continue;
        }
        // Requests run side by side, as on the websocket.
        let app = app.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            if let Some(reply) = app.dispatch_jsonrpc(&text, Some(conn)).await {
                let _ = tx.send(reply).await;
            }
        });
    }
}

/// How a request that orrery may end by restarting went.
#[derive(Debug, PartialEq)]
pub enum Watched {
    /// orrery answered.
    Answered(serde_json::Value),
    /// orrery refused it, with its code and message.
    Refused(i64, String),
    /// The connection closed without an answer, as when orrery restarts.
    Closed,
}

/// Sends one request to a running orrery, waits up to `limit` for the answer, and passes each
/// notification to `notified` meanwhile. `Err` when orrery can't be reached.
pub fn call_watching(
    path: &Path,
    method: &str,
    params: serde_json::Value,
    limit: std::time::Duration,
    mut notified: impl FnMut(&str, &serde_json::Value),
) -> Result<Watched> {
    use std::io::{BufRead, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(path)
        .with_context(|| format!("can't reach orrery at {}", path.display()))?;
    stream.set_read_timeout(Some(limit))?;
    let request = serde_json::json!({"jsonrpc": "2.0", "method": method, "params": params, "id": 1});
    let mut data = request.to_string().into_bytes();
    data.push(ETX);
    stream.write_all(&data)?;
    let mut reader = std::io::BufReader::new(stream);
    loop {
        let mut message = Vec::new();
        match reader.read_until(ETX, &mut message) {
            Ok(_) => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                anyhow::bail!("orrery didn't answer in {} seconds", limit.as_secs())
            }
            Err(_) => return Ok(Watched::Closed),
        }
        if message.pop() != Some(ETX) {
            return Ok(Watched::Closed);
        }
        let reply: serde_json::Value = serde_json::from_slice(&message)?;
        if reply["id"] != 1 {
            if let Some(method) = reply["method"].as_str() {
                notified(method, &reply["params"]);
            }
            continue;
        }
        if let Some(error) = reply.get("error") {
            let message = error["message"].as_str().unwrap_or("orrery refused the request").to_owned();
            return Ok(Watched::Refused(error["code"].as_i64().unwrap_or(0), message));
        }
        return Ok(Watched::Answered(reply["result"].clone()));
    }
}

/// Sends one JSON-RPC request to a running orrery over its unix socket and returns the result,
/// for the `orrery` command line. Blocking: the command line has no runtime.
pub fn call(path: &Path, method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
    use std::io::{BufRead, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(path).with_context(|| {
        format!("can't reach orrery at {}. Is it running? A different socket can be given with -u.", path.display())
    })?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    let request = serde_json::json!({"jsonrpc": "2.0", "method": method, "params": params, "id": 1});
    let mut data = request.to_string().into_bytes();
    data.push(ETX);
    stream.write_all(&data)?;
    let mut reader = std::io::BufReader::new(stream);
    loop {
        let mut message = Vec::new();
        reader.read_until(ETX, &mut message)?;
        if message.pop() != Some(ETX) {
            anyhow::bail!("orrery closed the connection without answering");
        }
        let reply: serde_json::Value = serde_json::from_slice(&message)?;
        // Notifications come too; the answer is the message with our id.
        if reply["id"] != 1 {
            continue;
        }
        if let Some(error) = reply.get("error") {
            anyhow::bail!("{}", error["message"].as_str().unwrap_or("orrery refused the request"));
        }
        return Ok(reply["result"].clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::server::Paths;
    use serde_json::Value;

    async fn app(dir: &Path) -> Arc<App> {
        let paths =
            Paths { data: dir.to_path_buf(), config_file: dir.join("moonraker.conf"), log_file: None, database: None };
        App::new(Config::parse("[server]\n").unwrap(), paths).unwrap()
    }

    async fn read_reply(stream: &mut UnixStream) -> Value {
        let mut buf = Vec::new();
        loop {
            let b = stream.read_u8().await.unwrap();
            if b == ETX {
                return serde_json::from_slice(&buf).unwrap();
            }
            buf.push(b);
        }
    }

    #[tokio::test]
    async fn answers_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let server = app(dir.path()).await;
        let path = dir.path().join("moonraker.sock");
        // A file left by a run that crashed is replaced.
        std::fs::write(&path, "").unwrap();
        let socket = start(&server, &path).await.unwrap().unwrap();

        let mut client = UnixStream::connect(&path).await.unwrap();
        client.write_all(b"{\"jsonrpc\": \"2.0\", \"method\": \"server.websocket.id\", \"id\": 7}\x03").await.unwrap();
        let reply = read_reply(&mut client).await;
        assert_eq!(reply["id"], 7);
        assert!(reply["result"]["websocket_id"].is_u64());

        client.write_all(b"not json\x03").await.unwrap();
        assert_eq!(read_reply(&mut client).await["error"]["code"], -32700);

        // A second orrery leaves the live socket alone.
        let other_dir = tempfile::tempdir().unwrap();
        let other = app(other_dir.path()).await;
        assert!(start(&other, &path).await.unwrap().is_none());

        drop(socket);
        assert!(!path.exists());
    }

    async fn call(stream: &mut UnixStream, id: u64, method: &str, params: Value) -> Value {
        let msg = serde_json::json!({"jsonrpc": "2.0", "method": method, "params": params, "id": id});
        stream.write_all(format!("{msg}\x03").as_bytes()).await.unwrap();
        loop {
            let reply = read_reply(stream).await;
            if reply["id"] == id {
                return reply;
            }
        }
    }

    #[tokio::test]
    async fn agent_gets_only_the_notifications_it_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let server = app(dir.path()).await;
        let path = dir.path().join("moonraker.sock");
        let _socket = start(&server, &path).await.unwrap().unwrap();
        let mut agent = UnixStream::connect(&path).await.unwrap();
        let mut frontend = UnixStream::connect(&path).await.unwrap();

        let names = serde_json::json!({"notifications": ["notify_klippy_ready"]});
        let reply = call(&mut frontend, 1, "orrery.agent.set_notifications", names.clone()).await;
        assert!(reply["error"].is_object(), "only agents may ask: {reply}");

        let identity = serde_json::json!({"client_name": "tester", "version": "1", "type": "agent", "url": ""});
        assert!(call(&mut agent, 2, "server.connection.identify", identity).await["result"].is_object());
        let bad = serde_json::json!({"notifications": ["klippy_ready"]});
        assert!(call(&mut agent, 3, "orrery.agent.set_notifications", bad).await["error"].is_object());
        assert_eq!(call(&mut agent, 4, "orrery.agent.set_notifications", names).await["result"], "ok");

        server.notify("proc_stat_update", vec![serde_json::json!({})]);
        server.notify("klippy_ready", vec![]);
        // The agent skips proc_stat_update; the frontend, which asked for nothing, gets both.
        assert_eq!(read_reply(&mut agent).await["method"], "notify_klippy_ready");
        let mut got = Vec::new();
        while got.len() < 2 {
            let method = read_reply(&mut frontend).await["method"].as_str().unwrap().to_owned();
            if method != "notify_agent_event" {
                got.push(method);
            }
        }
        assert_eq!(got, ["notify_proc_stat_update", "notify_klippy_ready"]);
    }

    #[tokio::test]
    async fn flushes_reply_before_closing_on_half_close() {
        let dir = tempfile::tempdir().unwrap();
        let server = app(dir.path()).await;
        let path = dir.path().join("moonraker.sock");
        let _socket = start(&server, &path).await.unwrap().unwrap();

        let mut client = UnixStream::connect(&path).await.unwrap();
        client.write_all(b"{\"jsonrpc\": \"2.0\", \"method\": \"server.websocket.id\", \"id\": 9}\x03").await.unwrap();
        client.shutdown().await.unwrap();
        let reply = read_reply(&mut client).await;
        assert_eq!(reply["id"], 9);
        assert!(reply["result"]["websocket_id"].is_u64());
    }
}
