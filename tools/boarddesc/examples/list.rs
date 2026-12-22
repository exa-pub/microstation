//! Writes the catalog of boards, `docs/catalog.md`, and their number in the README:
//! `cargo run --example list`.
fn main() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for (path, text) in boarddesc::list::files(&root).unwrap() {
        std::fs::write(root.join(path), text).unwrap();
        println!("{path}");
    }
}
