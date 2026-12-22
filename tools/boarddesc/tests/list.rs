//! The lists of boards for people follow the descriptors.
use std::path::Path;

#[test]
fn the_lists_of_boards_are_up_to_date() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for (path, want) in boarddesc::list::files(&root).unwrap() {
        let have = std::fs::read_to_string(root.join(path)).unwrap_or_default();
        assert!(
            have == want,
            "{path} is out of date: cd tools/boarddesc && cargo run --example list"
        );
    }
}
