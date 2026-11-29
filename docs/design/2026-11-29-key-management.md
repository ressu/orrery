# Managing API keys from the CLI and the API

**Decided (2026-11-29)** with the user, and built: `crates/orrery/src/config_edit.rs`, the
`orrery.access.key.*` methods in `access.rs`, and `orrery key create`, `role` and `delete`.

Today an admin can list, show and rotate keys, but adding a key, removing one, or changing its
role means editing `orrery.toml` by hand and restarting Orrery
([Keys](2026-11-20-authorization.md#keys)). This note adds three commands:

- **Create** adds the key to `orrery.toml` under its role, makes its secret, and prints it.
- **Delete** removes the key from `orrery.toml` and deletes its secret (user, 2026-11-29).
  Deleting only the secret would be a rotation, since the next start makes the key a new one.
- **Role** moves the key to another role's list, such as `printerdash` from `viewer` to
  `operator`, and keeps its secret (user, 2026-11-29).

All three take effect at once, without a restart. The config stays the only source of roles: a
key's role is the list it's in. This is the first time Orrery edits `orrery.toml`, so it also
adds an option that turns off every config edit (user, 2026-11-29; see
[Turning edits off](#turning-edits-off)). The editing rules come from
[Config upgrades](2026-11-22-config-upgrade.md#edits-dont-upgrade) and
[Editing orrery.toml](2026-11-21-logins.md#editing-orrerytoml-later).

## Commands

| CLI | API, at `admin` |
|---|---|
| `orrery key create <name> --role <role>` | `orrery.access.key.create {name, role}` |
| `orrery key delete <name>` | `orrery.access.key.delete {name}` |
| `orrery key role <name> <role>` | `orrery.access.key.set_role {name, role}` |

The CLI asks the running Orrery over the unix socket, as `orrery key rotate` does. The API
methods are Orrery's own; Moonraker has nothing like them. Each replies with the key's name and
role, and create also replies with the secret.

## Create

Given `orrery key create printerdash --role viewer`, Orrery:

1. **Checks the name and role** with the startup rules: letters, digits, `_` and `-`; not
   `moonraker`; `viewer`, `operator` or `admin`. A name the config already declares is refused,
   under any role, including an agent's key (`agent.<name>`):

   > The key printerdash is already listed under operator in orrery.toml.

2. **Edits `orrery.toml`** (see [The edit](#the-edit)), adding the name to the role's list:
   - A list gets the name at its end: `viewer = ["dashboard", "printerdash"]`.
   - A single name becomes a list: `viewer = "dashboard"` becomes
     `viewer = ["dashboard", "printerdash"]`.
   - Without that role, `viewer = ["printerdash"]` goes at the end of `[authorization.keys]`.
   - Without `[authorization.keys]`, the table goes at the end of the file.
   - Without `orrery.toml`, Orrery writes a new file with just that table.
3. **Makes the secret,** stores it, and starts accepting it, as for a key found at startup.
4. **Logs it and replies** with the secret. The audit line names the key, its role and who
   created it, never the secret.

## Delete

Given `orrery key delete printerdash`, Orrery:

1. **Checks that the key is in `[authorization.keys]`** (see
   [Keys declared elsewhere](#keys-declared-elsewhere)).
2. **Edits `orrery.toml`,** removing the name from its role's list. A list left empty stays,
   as `viewer = []`, so comments around it stay where they were. A single name,
   `viewer = "printerdash"`, also becomes `viewer = []`.
3. **Deletes the secret.** Connections that used the key lose its role at once, as after a
   rotation.
4. **Logs it and replies.** The audit line names the key, its role and who deleted it.

## Role

Given `orrery key role printerdash operator`, Orrery:

1. **Checks that the key is in `[authorization.keys]`** (see
   [Keys declared elsewhere](#keys-declared-elsewhere)), and that the role is one of the three.
   A key that already has the role changes nothing, and the reply says so.
2. **Edits `orrery.toml`,** in one write: the name leaves its old list, as for delete, and joins
   the new one, as for create.
3. **Keeps the secret.** Clients that use the key keep working, and connections that used it get
   the new role at once, whether it's higher or lower.
4. **Logs it and replies.** The audit line names the key, its old and new roles, and who
   changed it.

## Keys declared elsewhere

Delete and role work only on keys in `[authorization.keys]`. The others are declared elsewhere,
so they're refused with where to look:

| Key | Delete | Role |
|---|---|---|
| An agent's, `agent.<name>` | Remove `[agent.<name>]` from `orrery.toml` | Set `role` in `[agent.<name>]` |
| `moonraker` | Set `[moonraker_compat] legacy_api_key = false` | Set `[moonraker_compat] legacy_api_key` to the role |

## The edit

Create, delete and role share one way of editing the file:

1. **Check that edits are on** (see [Turning edits off](#turning-edits-off)).
2. **The file** is the one Orrery read at startup: the one `-c` names, or `config/orrery.toml`
   in the data folder. `moonraker.conf` is never edited.
3. **Check that it hasn't changed since Orrery started** (see
   [Someone else's edit](#someone-elses-edit)).
4. **Change only `[authorization.keys]`,** keeping comments, blank lines and order. The table
   is found wherever the file puts it: as a table, as `[authorization]` with a `keys` table
   inside, or as dotted keys.
5. **Read the edited text back** through the same code as at startup, and check that it gives
   the same keys as before, apart from the one change. If not, nothing is written.
6. **Write it** to a temporary file in the same folder, then rename it over the old one, so a
   crash leaves the old file. The new file keeps the old one's mode.

### No restart

Orrery runs with the `orrery.toml` it read at startup. Step 3 makes sure the file still says
the same, so after the edit the only difference between the file and what Orrery runs with is
the one key. Applying just that key is the same as restarting. That's why these commands need
no general config reload; [Config reload](2026-11-25-config-reload-and-export.md) stays a
separate, later idea.

After an edit, Orrery's digest of the file is the edited file's, so the next edit works without
a restart too.

## Someone else's edit

A person may edit `orrery.toml` while Orrery runs, in Fluidd or over SSH. Orrery keeps a
SHA-256 of the file as it read it at startup. Before an edit it reads the file again; if the
digest differs, the edit is refused:

> orrery.toml changed since Orrery started. Restart Orrery to load it, then try again.

The digest is checked once more just before the rename, which narrows the window for an edit
that lands in between. Locking the file would not help: editors don't take locks.

## Turning edits off

An admin who wants `orrery.toml` changed only by hand turns off every feature that edits the
config (user, 2026-11-29):

```toml
[server]
config_edits = false
```

- **The default is `true`.** It's an Orrery option, so it works only in `orrery.toml`; the
  conversion from `moonraker.conf` never sets it.
- **It covers every feature that edits the config's contents,** today create, delete and
  role, and later ones such as giving users roles and the config command for installers
  ([Config upgrades](2026-11-22-config-upgrade.md#later-a-config-tool-for-installers)).
  A new feature that edits the config checks it too.
- **Not the file API** (user, 2026-11-29). A person who writes `orrery.toml` through
  `server.files.*`, such as with Fluidd's config editor, replaces the whole file with their own;
  Orrery doesn't edit its contents. That works as before, at `admin`.
- **`orrery config upgrade` checks it too** (user, 2026-11-29), and refuses with the option's
  name. `--force` upgrades the file anyway, since the person running it has asked for the
  edit.
- **Changes that don't touch the config still work:** list, show and rotate, since a secret
  lives in the database.
- **A refused edit says why and what to do instead:**

  > Orrery doesn't edit orrery.toml: [server] config_edits is false. Edit orrery.toml by hand,
  > then restart Orrery.

  `orrery config upgrade`'s refusal adds: "To upgrade it anyway, run it again with --force."

- **It's read at startup,** like the rest of the file. Turning it back on means editing the
  file by hand and restarting; no command changes it.

## Capability

`server.info`'s `capabilities` gets an `orrery_api_keys` entry
([Capabilities](2026-11-27-capabilities.md)), so a client that manages keys, such as a
frontend's settings page, can find out what it may do. It names the methods a client can call,
not Orrery's settings behind them (user, 2026-11-29): `config_edits` is Orrery's own business,
and a client only needs to know which calls work.

```json
"orrery_api_keys": {
  "version": 1,
  "roles": ["viewer", "operator", "admin"],
  "methods": ["list", "get", "rotate", "create", "delete", "set_role"]
}
```

- **The `orrery_` prefix** says the entry is Orrery's own (user, 2026-11-29). The other
  capabilities have no vendor name, so Moonraker could take them up; these methods exist only
  in Orrery, as `orrery.access.key.*` does, so the name says so.
- **`methods`** are the `orrery.access.key.*` methods this server answers. `list`, `get` and
  `rotate` work only on the database, so they're always there. `create`, `delete` and
  `set_role` edit `orrery.toml`, so they're listed only while config edits are on. A method
  that isn't listed is refused.
- **`roles`** are the roles `create` and `set_role` take, as `file_formats` lists formats.
- **`server.info` is at `viewer`,** so every client sees the entry; calling the methods still
  needs `admin`.
- **Version 1** is this shape and these six methods. A new method is an addition a client can
  ignore, so it joins `methods` without a new version.

It goes in `docs/capabilities.md` and the capabilities conformance case when the commands are
built. The case checks the entry with `config_edits` on and off.

## Library and footprint

`toml_edit` keeps comments, blank lines and key order, and Cargo uses it for `cargo add`. It
comes from the same project as the `toml` crate Orrery already uses, and shares its parser and
writer, so it brings no other crate. On the aarch64 musl release build it adds 160 KB, about
1.5% of Orrery's 10.7 MB (measured 2026-11-29, `spikes/toml-edit`).

## Docs that change

- The authorization note's "To create or delete a key, edit `orrery.toml`" and `keys.rs`'s
  module comment say that these commands edit it.
- `docs/configuration/access.md` gets the three commands.
- `docs/configuration/README.md` gets `config_edits` under `[server]`, marked as Orrery's own.
- `docs/capabilities.md` gets `orrery_api_keys`, and the capabilities note says when a
  capability gets the `orrery_` prefix.
- The config-upgrade note says that `orrery config upgrade` checks `config_edits`, and takes
  `--force`.

## Testing

- **Unit tests** for the edit, each with a file before and after, including comments: adding to
  a list, to a single name, to a missing role, a missing table and a missing file; removing the
  last name and one of several; moving a name between roles; dotted keys; and a name that
  exists or doesn't.
- **The checks before an edit:** with `config_edits = false`, and after the file changed, an
  edit is refused and writes nothing; two edits in a row both work.
- **`cargo test` cases** through the API and the CLI: create, delete, and role, including an
  open connection losing a deleted key's role and getting a changed one. They're Orrery's own,
  so they don't go in the conformance suite; the capabilities case only checks the new entry.
- **On bluev2:** create a key, use it, change its role, restart Orrery and check that it still
  works with the same secret and role; delete it and check that it's gone from the file and
  stops working; and check that the file's comments survived each edit.

## Settled

- **The capability** is `orrery_api_keys`, with `roles` and `methods` (user, 2026-11-29).
- **Fluidd** has no way to manage keys, so this is the CLI and the API only, which is fine
  (user, 2026-11-29).
