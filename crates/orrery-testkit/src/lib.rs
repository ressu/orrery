//! Starting a Moonraker-compatible server for a test, and talking to it: a data folder, a
//! free port, the server process, JSON-RPC and HTTP clients, and partial JSON matching. The
//! conformance suite and Orrery's integration tests both use it.
//!
//! See `docs/design/2026-11-25-conformance-and-integration-tests.md`.

pub mod client;
pub mod matcher;
pub mod server;

pub use fake_klippy;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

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
