//! Starting a Moonraker-compatible server for a test, and talking to it: a data folder, a
//! free port, the server process, JSON-RPC and HTTP clients, and partial JSON matching. The
//! conformance suite and Orrery's integration tests both use it.
//!
//! See `docs/design/2026-11-25-conformance-and-integration-tests.md`.

pub mod client;
pub mod matcher;
pub mod server;

pub use fake_klippy;
