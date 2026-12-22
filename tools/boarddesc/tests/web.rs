//! The installer's list of boards follows the descriptors and the partition tables.
use std::path::Path;

#[test]
fn the_installers_boards_are_up_to_date() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let have = std::fs::read_to_string(root.join(boarddesc::web::FILE)).unwrap_or_default();
    assert!(
        have == boarddesc::web::boards_js(&root).unwrap(),
        "{} is out of date: cd tools/boarddesc && cargo run --example web",
        boarddesc::web::FILE
    );
}
