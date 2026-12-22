//! Writes the installer's list of boards: `cargo run --example web`.
fn main() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::write(root.join(boarddesc::web::FILE), boarddesc::web::boards_js(&root).unwrap()).unwrap();
    println!("{}", boarddesc::web::FILE);
}
