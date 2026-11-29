//! Starting a Moonraker-compatible server for a test, and talking to it: a data folder, a
//! free port, the server process, JSON-RPC and HTTP clients, and partial JSON matching. The
//! conformance suite and Orrery's integration tests both use it.
//!
//! See `docs/design/2026-11-25-conformance-and-integration-tests.md`.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

pub mod client;
pub mod klippy;
pub mod matcher;
pub mod orrery;
pub mod server;

pub use client::{Transport, agent_identify, assert_error, assert_error_like, until_error};
pub use fake_klippy;
pub use matcher::assert_includes;
pub use orrery::{Orrery, fixture};

/// How long a notification, a call the server relays, or a request to Klippy may take, as in the
/// conformance cases.
pub const WAIT: Duration = Duration::from_secs(3);

/// An HTTP client for talking to a server under test.
///
/// A test talks plain HTTP, but when Cargo builds a whole workspace at once, reqwest gets the
/// agents' `rustls-no-provider` feature, and building a client panics until a TLS crypto
/// provider is installed. So the first call installs the pure-Rust one the agents use.
pub fn http_client() -> reqwest::Client {
    static PROVIDER: std::sync::Once = std::sync::Once::new();
    PROVIDER.call_once(|| {
        // Err means another provider is installed already, which is as good.
        let _ = rustls::crypto::CryptoProvider::install_default(rustls_rustcrypto::provider());
    });
    reqwest::Client::new()
}

/// Writes an executable file, such as a script that a test then runs, with permissions `mode`.
///
/// A file the test process writes itself can't always run straight away. While another test
/// thread starts a program, its child process briefly holds every file the test process has
/// open, and Linux refuses to run a file that's open for writing: "Text file busy". So another
/// process writes the file, and the test process never opens it for writing.
pub fn write_executable(path: &Path, content: &str, mode: u32) {
    let mut child = Command::new("sh")
        .args(["-c", r#"cat > "$1" && chmod "$2" "$1""#, "sh"])
        .arg(path)
        .arg(format!("{mode:o}"))
        .stdin(Stdio::piped())
        .spawn()
        .expect("starting sh to write an executable");
    child.stdin.take().expect("sh's input").write_all(content.as_bytes()).expect("writing to sh");
    let status = child.wait().expect("waiting for sh");
    assert!(status.success(), "writing {} failed: {status}", path.display());
}
