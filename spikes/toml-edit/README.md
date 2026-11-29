# toml_edit spike

What does editing `orrery.toml` with its comments kept add to Orrery's binary? Orrery already
reads TOML with the `toml` crate. `baseline` reads a file the same way; `toml_edit` also makes
the edit `orrery key create` needs (docs/design/2026-11-29-key-management.md): a name added to a
role's list in `[authorization.keys]`, keeping comments and layout.

```
cargo run --bin baseline -- sample.toml
cargo run --features toml_edit --bin toml_edit -- sample.toml
```

## Results (2026-11-29)

Release builds for `aarch64-unknown-linux-musl`, stripped, thin LTO, with `toml` 1.2 and the
features Orrery uses. `toml_edit` 0.25 is built without its defaults, with `parse` and
`display`. It shares `toml_parser`, `toml_writer`, `toml_datetime` and `indexmap` with `toml`,
so it brings no other crate.

| Binary | Size | Added |
|---|---|---|
| `baseline` | 640 KB | |
| `toml_edit` | 800 KB | 160 KB |

For scale, Orrery's aarch64 binary is 10.7 MB, so `toml_edit` would add about 1.5%. The login
crates added 112 KB.
