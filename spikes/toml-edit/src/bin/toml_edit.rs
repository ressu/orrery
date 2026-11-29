//! Reading, plus the edit `orrery key create` makes: a name added to a role's list in
//! [authorization.keys], with the file's comments and layout kept.
#[path = "../common.rs"]
mod common;

use toml_edit::{Array, DocumentMut, Item, Table, Value, value};

fn main() {
    let text = common::input();
    println!("{}", common::read(&text));
    let mut doc: DocumentMut = text.parse().expect("valid TOML");
    let auth = doc.entry("authorization").or_insert_with(|| {
        let mut t = Table::new();
        t.set_implicit(true);
        Item::Table(t)
    });
    let keys = auth.as_table_like_mut().expect("a table").entry("keys").or_insert(Item::Table(Table::new()));
    let keys = keys.as_table_like_mut().expect("a table");
    match keys.get_mut("viewer") {
        Some(Item::Value(Value::Array(list))) => list.push("printerdash"),
        Some(item @ Item::Value(Value::String(_))) => {
            let old = item.as_str().unwrap_or_default().to_owned();
            let mut list = Array::new();
            list.push(old);
            list.push("printerdash");
            *item = value(list);
        }
        _ => {
            let mut list = Array::new();
            list.push("printerdash");
            keys.insert("viewer", value(list));
        }
    }
    print!("{doc}");
}
