//! Keeps the generated SDK artefacts in sync with the import table (`src/api.rs`).
//!
//! `UPDATE_GENERATED=1 cargo test --test generated` rewrites them; otherwise the test fails when
//! they differ, so the Rust `extern` block, the C header and API.md cannot drift from the ABI.

use apprt::api::{gen, IMPORTS};
use std::path::PathBuf;

fn sdk() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../sdk")
}

fn check(path: PathBuf, expected: String) {
    let update = std::env::var_os("UPDATE_GENERATED").is_some();
    let current = std::fs::read_to_string(&path).unwrap_or_default();
    if current == expected {
        return;
    }
    if update {
        std::fs::write(&path, expected).unwrap();
        eprintln!("updated {}", path.display());
    } else {
        panic!(
            "{} is out of date; run `UPDATE_GENERATED=1 cargo test --test generated`",
            path.display()
        );
    }
}

fn spliced(path: &PathBuf, body: &str) -> String {
    let current =
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    gen::splice(&current, body)
        .unwrap_or_else(|| panic!("{}: generated-region markers missing", path.display()))
}

#[test]
fn rust_raw_is_current() {
    check(sdk().join("rust/m5app/src/raw.rs"), gen::rust_raw());
}

#[test]
fn c_header_is_current() {
    let path = sdk().join("c/m5app.h");
    let text = spliced(&path, &gen::c_decls());
    check(path, text);
}

#[test]
fn api_md_is_current() {
    let path = sdk().join("API.md");
    let text = spliced(&path, &gen::md_list());
    check(path, text.clone());
    // Every import is documented, and the document stays small enough to ship on the device.
    for d in IMPORTS {
        assert!(
            text.contains(&format!("m5_{}(", d.name)),
            "{} missing",
            d.name
        );
    }
    assert!(text.len() <= 16 * 1024, "API.md is {} bytes", text.len());
}
