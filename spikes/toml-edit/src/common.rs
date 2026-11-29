//! What both binaries do: read orrery.toml as Orrery does, with the `toml` crate.
#![allow(dead_code)]

pub fn read(text: &str) -> serde_json::Value {
    let table: toml::Table = toml::from_str(text).expect("valid TOML");
    serde_json::to_value(table).expect("TOML as JSON")
}

pub fn input() -> String {
    std::fs::read_to_string(std::env::args().nth(1).expect("usage: <bin> <orrery.toml>")).expect("readable file")
}
