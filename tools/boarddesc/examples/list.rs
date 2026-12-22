//! Writes the lists of boards for people, `docs/boards.md` and the README's:
//! `cargo run --example list`.
fn main() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for (path, text) in boarddesc::list::files(&root).unwrap() {
        std::fs::write(root.join(path), text).unwrap();
        println!("{path}");
    }
}
