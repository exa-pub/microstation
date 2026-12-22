//! The boards of the installer (`web/flash`) and of the release files (`tools/ci/plan.py`):
//! `web/flash/public/js/board-data.js`, one JSON object per board and line.
//! `cargo run --example web` writes it, and `tests/web.rs` fails when it is out of date.
use std::fmt::Write as _;
use std::path::Path;

use crate::list::{controls, name, too_small};
use crate::Board;

pub const FILE: &str = "web/flash/public/js/board-data.js";

/// The groups of the installer's list, by UI profile.
const KINDS: [(&str, &str); 5] = [
    ("touch-rect", "Touch screen"),
    ("round", "Round screen"),
    ("compact", "Small colour screen with keys"),
    ("oled", "OLED with keys"),
    ("epaper", "E-paper and reflective screen"),
];

/// The partition table a board ships with, as firmware/build.sh picks it.
fn table(b: &Board) -> &'static str {
    match (b.chip.soc.as_str(), b.chip.flash_mb) {
        ("esp32p4", _) => "partitions-p4.csv",
        (_, 8) => "partitions-8mb.csv",
        _ => "partitions.csv",
    }
}

/// Where the settings (`kv`) start in a partition table.
fn settings_at(csv: &str) -> Option<u32> {
    let row = csv.lines().find(|l| l.starts_with("kv,"))?;
    let offset = row.split(',').nth(3)?.trim();
    u32::from_str_radix(offset.strip_prefix("0x")?, 16).ok()
}

fn json(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The file's text, from the descriptors and the partition tables below the repository's `root`.
pub fn boards_js(root: &Path) -> Result<String, String> {
    let boards = crate::all(&root.join("boards"))?;
    let mut s = String::from(
        "// The boards with release files, from boards/*/board.toml. Written by tools/boarddesc:\n\
         // cd tools/boarddesc && cargo run --example web\n\
         export const BOARD_DATA = [\n",
    );
    for (profile, kind) in KINDS {
        let mut of: Vec<&Board> = boards
            .iter()
            .map(|(_, b)| b)
            .filter(|b| !too_small(b) && b.ui_profile() == Ok(profile))
            .collect();
        of.sort_by_key(|b| name(b).to_lowercase());
        for b in of {
            let csv = std::fs::read_to_string(root.join("firmware").join(table(b)))
                .map_err(|e| format!("{}: {e}", table(b)))?;
            let kv = settings_at(&csv).ok_or(format!("{}: no kv partition", table(b)))?;
            let sc = &b.screen;
            let _ = write!(
                s,
                "  {{\"id\":{},\"name\":{},\"vendor\":{},\"kind\":{},\"soc\":{},\"flashMb\":{},\"settingsAt\":{kv},\"screen\":\"{}×{}\",\"input\":{},\"hardware\":{},\"url\":{}",
                json(&b.station.id),
                json(&name(b)),
                json(&b.board.vendor),
                json(kind),
                json(&b.chip.soc),
                b.chip.flash_mb,
                sc.pixels[0] * sc.scale,
                sc.pixels[1] * sc.scale,
                json(&controls(b)),
                b.board.verified.as_deref() == Some("hardware"),
                json(&b.board.url),
            );
            if let Some(limit) = &b.board.limit {
                let _ = write!(s, ",\"limit\":{}", json(limit));
            }
            s.push_str("},\n");
        }
    }
    s.push_str("];\n");
    Ok(s)
}
