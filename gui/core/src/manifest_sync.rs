//! `gui/` is its own Cargo workspace, so it repeats some of the root
//! manifest's tables. These tests keep the two copies equal.

use toml::{Table, Value};

fn manifests() -> (Table, Table) {
    let parse = |text: &str| text.parse::<Table>().expect("a manifest");
    (
        parse(include_str!("../../../Cargo.toml")),
        parse(include_str!("../../Cargo.toml")),
    )
}

#[rstest::rstest]
#[case::package(&["workspace", "package"])]
#[case::lints(&["workspace", "lints"])]
#[case::release_profile(&["profile", "release"])]
#[case::dev_profile(&["profile", "dev"])]
fn the_tables_are_the_root_ones(#[case] path: &[&str]) {
    let (root, gui) = manifests();
    let table = |manifest: Table| {
        path.iter().fold(Value::Table(manifest), |value, key| {
            value.get(key).cloned().expect("the table")
        })
    };
    assert_eq!(table(gui), table(root), "{path:?}");
}

#[test]
fn shared_dependencies_are_declared_as_in_the_root() {
    let (root, gui) = manifests();
    let dependencies = |manifest: &Table| {
        manifest["workspace"]["dependencies"]
            .as_table()
            .expect("dependencies")
            .clone()
    };
    let root = dependencies(&root);
    for (name, mut declared) in dependencies(&gui) {
        // The same crate, seen from gui/
        if let Some(path) = declared.get_mut("path") {
            let from_gui = path.as_str().expect("a path");
            *path = from_gui.trim_start_matches("../").into();
        }
        assert_eq!(Some(&declared), root.get(&name), "{name}");
    }
}
