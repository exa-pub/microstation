//! The list of boards for people: `docs/boards.md` (a table per kind of screen) and the names in
//! the README's "Supported boards". `cargo run --example list` writes both, and
//! `tests/list.rs` fails when they are out of date.
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use crate::Board;

/// The kinds of screen, by UI profile: (profile, heading).
const KINDS: [(&str, &str); 5] = [
    ("touch-rect", "Touch screen"),
    ("round", "Round screen"),
    ("compact", "Small colour screen with keys"),
    ("oled", "OLED with keys"),
    ("epaper", "E-paper and reflective screen"),
];

const BEGIN: &str = "<!-- boards: written by tools/boarddesc (cargo run --example list) -->\n";
const END: &str = "<!-- /boards -->\n";

/// Vendors that name no maker: their boards go by their own names.
const NO_MAKER: [&str; 4] = ["DIY", "Generic", "Unbranded", "xiaozhi"];

fn released(b: &Board) -> bool {
    b.board.verified.as_deref() == Some("hardware")
}

/// No room for the QR codes of the WiFi setup and the sign-in: a 32 pixel OLED, a round glass
/// that cuts their corners (`crates/stationsim/tests/boards.rs` reads the code on every screen).
fn too_small(b: &Board) -> bool {
    b.pixels()[1] < if b.ui_profile() == Ok("round") { 240 } else { 64 }
}

/// The boards of a kind that can be set up, by name.
fn of_kind<'a>(boards: &'a [(String, Board)], profile: &str) -> Vec<&'a Board> {
    let mut v: Vec<&Board> = boards
        .iter()
        .map(|(_, b)| b)
        .filter(|b| b.screen.is_some() && !too_small(b) && b.ui_profile() == Ok(profile))
        .collect();
    v.sort_by_key(|b| b.station.name.to_lowercase());
    v
}

fn input(b: &Board) -> String {
    let keys = match b.keys_class() {
        "Abc" => "3 touch keys",
        "Knob" => "knob",
        "One" => "1 key",
        "Two" => "2 keys",
        "Three" => "3 keys",
        _ => "",
    };
    match (b.input.touch.is_some(), keys) {
        (true, "") => "touch".into(),
        (true, k) => format!("touch, {k}"),
        (false, k) => k.into(),
    }
}

/// As `BoardCaps::duplex_calls`: full duplex needs the speaker's signal, or a DSP that cancels it.
fn full_duplex(b: &Board) -> bool {
    let a = &b.audio;
    a.duplex.as_deref() == Some("full")
        && matches!(a.echo_ref.as_deref(), Some("codec-internal" | "board-loopback" | "dsp"))
}

/// `docs/boards.md`.
pub fn page(boards: &[(String, Board)]) -> String {
    let mut s = String::from(
        "<!-- Written by tools/boarddesc: cd tools/boarddesc && cargo run --example list -->\n\
         # Boards\n\n\
         **Released** boards are tested on hardware and have release files. All others work in the\n\
         emulator only: [what that means](../README.md#supported-boards),\n\
         [how to try one](install/other-boards.md).\n\n\
         - **Id:** what `firmware/build.sh` and `boards/` call the board.\n\
         - **Calls:** *full duplex*: you can talk over the bot; *in turns*: you interrupt it with a\n  \
         tap or a key.\n\
         - The ESP32-P4 boards need chip revision v3.\n",
    );
    for (profile, heading) in KINDS {
        let of = of_kind(boards, profile);
        let _ = write!(
            s,
            "\n## {heading} ({})\n\n| Board | Id | Chip | Screen | Input | Calls |\n| --- | --- | --- | --- | --- | --- |\n",
            of.len()
        );
        for b in of {
            let sc = b.screen.as_ref().expect("a screen");
            let name = &b.station.name;
            let note = match (&b.board.limit, released(b)) {
                (_, true) => " (**released**)".to_string(),
                (Some(l), _) => format!(" ({l})"),
                _ => String::new(),
            };
            let _ = writeln!(
                s,
                "| {name}{note} | `{}` | {} | {}×{} | {} | {} |",
                b.station.id,
                match b.chip.soc.as_str() {
                    "esp32" => "ESP32",
                    "esp32p4" => "ESP32-P4",
                    _ => "ESP32-S3",
                },
                sc.pixels[0] * sc.scale,
                sc.pixels[1] * sc.scale,
                input(b),
                if full_duplex(b) { "full duplex" } else { "in turns" },
            );
        }
    }
    s.push_str(
        "\n## Not usable yet\n\n\
         These screens are too small for the QR codes of the WiFi setup and the sign-in:\n\n",
    );
    for (_, b) in boards.iter().filter(|(_, b)| b.screen.is_some() && too_small(b)) {
        let [w, h] = b.pixels();
        let _ = writeln!(s, "- {}, {w}×{h}", b.station.name);
    }
    s
}

/// The README's part: the names of the boards that work in the emulator, by kind and maker.
pub fn names(boards: &[(String, Board)]) -> String {
    let kinds = KINDS.map(|(profile, heading)| {
        let of: Vec<&Board> = of_kind(boards, profile).into_iter().filter(|b| !released(b)).collect();
        (heading, of)
    });
    let total: usize = kinds.iter().map(|(_, of)| of.len()).sum();
    let mut s = format!("**{total} boards, by kind of screen:**\n\n");
    for (heading, of) in kinds {
        let mut makers: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for b in &of {
            let (vendor, name) = (b.board.vendor.as_str(), b.station.name.as_str());
            makers
                .entry(vendor.to_string())
                .or_default()
                .push(name.strip_prefix(vendor).map_or(name, str::trim_start));
        }
        // a maker with one board here has no line of its own
        let mut others = Vec::new();
        let _ = write!(s, "<details>\n<summary>{heading}: <b>{}</b></summary>\n\n", of.len());
        for (maker, names) in &makers {
            if names.len() > 1 && !NO_MAKER.contains(&maker.as_str()) {
                let _ = writeln!(s, "- **{maker}:** {}", names.join(", "));
            }
        }
        for b in &of {
            let v = b.board.vendor.as_str();
            if makers[v].len() == 1 || NO_MAKER.contains(&v) {
                others.push(b.station.name.as_str());
            }
        }
        if !others.is_empty() {
            let _ = writeln!(s, "- {}", others.join(", "));
        }
        s.push_str("\n</details>\n");
    }
    s
}

/// `readme` with the names between its markers brought up to date.
pub fn readme(readme: &str, boards: &[(String, Board)]) -> Result<String, String> {
    let (head, rest) = readme.split_once(BEGIN).ok_or(format!("README.md: no {BEGIN:?}"))?;
    let (_, tail) = rest.split_once(END).ok_or(format!("README.md: no {END:?}"))?;
    Ok(format!("{head}{BEGIN}\n{}\n{END}{tail}", names(boards)))
}

/// The two files below the repository's `root` as they should be: (path, text).
pub fn files(root: &Path) -> Result<[(&'static str, String); 2], String> {
    let boards = crate::all(&root.join("boards"))?;
    let old = std::fs::read_to_string(root.join("README.md")).map_err(|e| format!("README.md: {e}"))?;
    Ok([("docs/boards.md", page(&boards)), ("README.md", readme(&old, &boards)?)])
}
