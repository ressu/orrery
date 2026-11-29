//! Reading only: the size the toml_edit binary is measured against.
#[path = "../common.rs"]
mod common;

fn main() {
    println!("{}", common::read(&common::input()));
}
