# Conformance cases and integration tests

**Proposal 2026-11-25; decided 2026-11-29.** The plan is below, under [Plan](#plan).

## The problem

The conformance suite was made to check that Orrery answers as Moonraker does, with Moonraker as
the reference: a case is right when it passes against Moonraker. Over time it also became
Orrery's integration tests. On 2026-11-29, 34 of its 114 cases ran against Orrery only
(`targets: [orrery]`), up from 25 of 97 on 2026-11-25:

| Area | Cases | What they test |
|---|---|---|
| `agents/` | 11 | Agents, their keys, history fields, the Spoolman and update agents |
| `auth/` | 9 | Roles, keys, proxy logins, lockout, `force_logins`, one-shot tokens |
| `files/` | 6 | File readers (UFP, binary G-code, 3MF), `file_info`, Orrery's file watcher |
| `server/` | 4 | Capabilities, the Moonraker version clients are told |
| `actions/` | 3 | Actions and buttons |
| `update/` | 1 | The update agent |

Every case that writes `orrery.toml` is one of them, so the shared cases still check only what
Moonraker has.

Mixing the two causes trouble:

- **No reference.** An Orrery-only case is right only because we wrote it so; the design note
  is the spec.
- **The case format grows** to express Orrery's features: agent steps, `save`, `disk`.
- **They run outside `cargo test`,** and a failure is a diff, not a test to step through.
- **`docs/regressions.md` gets muddled.** It lists the differences that conformance cases
  check, but many of its entries are checked only by Orrery-only cases. That's how Orrery's
  own features ended up described as regressions.

## Proposal

1. **A conformance case runs against Moonraker.** `targets: [orrery]` goes away, and the runner
   gets no Orrery-only features. Snapshots, `ignore` paths, transports, `known_regression`, and
   the fake Klippy stay: they're what comparing two servers needs.
2. **Integration tests use `cargo test`,** like `crates/orrery-spoolman/tests/agent.rs` and
   `crates/orrery-agent/tests/client.rs` already do. A test-support library, taken from the
   conformance crate, starts Orrery with a temporary data folder and `orrery.toml`, and has the
   fake Klippy (already the `fake-klippy` crate), websocket and HTTP clients, and a test agent.
3. **Port the cases** one area at a time, to `crates/orrery/tests/` and the agents' crates.
   Much of `update/agent` may fit the updater's unit tests instead.
4. **`docs/regressions.md` keeps only what a shared case checks.** The parts of an entry that
   only an Orrery-only case checks move to `docs/comparison.md`. For example, `auth-roles` stays,
   since `auth/untrusted` and others run against both servers, while `history-aux-fields` and
   `spoolman-agent` move.

## Decisions

- **A new crate, `orrery-testkit`,** holds the test support. Both the conformance runner and the
  cargo tests use it, so neither depends on the other.
- **Tests run the built `orrery` binary** as a process, as the conformance runner does. A test
  sees what a client sees, and the cases port almost step for step.
- **All 34 cases move now,** one area at a time. Until the last one moves, no new Orrery-only
  case is added.
- **Step 4 sorts by what an entry is, not by its case** (user, 2026-11-29). A regression is
  something Orrery lacks next to Moonraker, and stays in `docs/regressions.md` with or without a
  case. A deliberate difference goes in a new `docs/differences.md`, with the same entry format;
  a case that shows one is marked `known_difference`. `docs/comparison.md` stays the overview.
  The words are in `docs/development.md`, "Words".

## Plan

### `orrery-testkit`

It takes from the conformance crate what starting and talking to a server needs:

- **The server:** a temporary data folder (`DataDir`), its `orrery.toml` and files, starting
  Orrery on a free port (`free_port`), and stopping it when the test ends.
- **Clients:** `RpcClient` over the websocket and the unix socket, and `HttpClient`, with
  notifications and the replies a test agent gives.
- **Matching:** the partial JSON match the cases use (`mismatches`), as an assertion that says
  which fields differ.
- **The fake Klippy:** the `fake-klippy` crate, started from a script, as today.

What stays in the conformance crate is what comparing two servers needs: the case format, the
runner, snapshots, and starting Moonraker.

A test reads like this:

```rust
#[tokio::test]
async fn a_login_adds_the_users_role() {
    let orrery = Orrery::new()
        .orrery_toml("[authorization.users]\noperator = [\"olive\"]")
        .klippy("ready")
        .start()
        .await;
    let ws = orrery.ws().await;
    let created = ws.call("access.post_user", json!({"username": "olive", "password": "pw1"})).await;
    assert_includes(&created, json!({"username": "olive", "action": "user_created"}));
}
```

Tests that start agents, such as the Spoolman or update agent, use the binaries Cargo builds
next to `orrery`. `cargo test` builds a crate's binaries only for that crate's own tests, so
`orrery-updater` isn't built for Orrery's; `just test` and CI run `cargo build --workspace
--bins` first. A test that can't find one says which binary is missing and how to build it.

### Where the tests go

One file per area in `crates/orrery/tests/`: `auth.rs`, `agents.rs`, `actions.rs`, `files.rs`,
`server.rs`, and `update.rs`. A case becomes one test, or a few where it checks several things.
A test that checks only an agent's own behavior moves to that agent's crate instead, and parts
of `update/agent` may become unit tests of the updater.

### Changes, in order

1. **`orrery-testkit`:** the code moves out of the conformance crate, which then uses it. The
   conformance cases run as before. *Done.*
2. **One change for each area,** `server`, `auth`, `files`, `actions`, `agents`, and `update`
   (*all done*): the tests are added and the YAML cases removed in the same change, with
   `conformance/coverage.md` and `docs/regressions.md` pointing at the tests.
3. **The runner drops `targets`** and what only Orrery-only cases used, such as `via` on agent
   steps. `conformance/README.md` says that a case runs against Moonraker. *Done.*
4. **`docs/regressions.md` keeps only what Orrery lacks,** and the differences move to
   `docs/differences.md`, as decided above, not as item 4 of the proposal says. *Done.*
