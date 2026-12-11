# Orrery Project Rules

## Architecture

- **No special treatment for Orrery**: Do not treat Orrery as a special case anywhere in the codebase (updater, agents, configuration, error handling, or elsewhere). Features, behaviors, and error messages must be built on the same general mechanisms offered for other tools. If Orrery cannot fit those general cases, fix the general design rather than adding an `orrery`-specific exception.
- **General mechanisms over overlapping or special-cased features**: Avoid creating overlapping pipelines or special-casing specific tools (`klipper_estimator`, `moonraker`, built-in formats). Bundle built-in or optional integrations as self-contained `[presets]` that generate standard configuration entries, and treat selectors (such as file extensions) as chainable filters rather than exclusive locks.

## Testing

- **Build agent binaries before running `orrery` integration tests**: `orrery` integration tests (such as `cargo test -p orrery --test update`) spawn compiled agent binaries from `target/debug/` (e.g., `orrery-updater`), which `cargo test -p orrery` does not rebuild. Run `cargo build --workspace --bins` (or `cargo build -p <agent>` / `just test`) before running integration tests that exercise agents.
