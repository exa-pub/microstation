//! The catalog of boards for people: `docs/catalog.md`, and the count in the README.
//! `cargo run --example list` writes both; `tests/list.rs` fails when they are out of date.
use std::fmt::Write as _;
use std::path::Path;

use crate::{chip_kind, Board};

/// The UIs: (profile, name, what it is made for).
const UIS: [(&str, &str, &str); 5] = [
    ("touch-rect", "Touch", "colour touch screens; lists and buttons under the finger"),
    ("round", "Round", "round colour screens; lists turn like a dial, by touch, knob or keys"),
    ("compact", "Compact", "small colour screens without touch, one to three keys"),
    ("oled", "OLED", "128×64 black and white screens, one to three keys"),
    ("epaper", "E-paper", "e-paper and reflective screens, two keys; few, slow redraws"),
];

const BEGIN: &str = "<!-- count: written by tools/boarddesc (cargo run --example list) -->";
const END: &str = "<!-- /count -->";

/// Vendors that name no maker: their boards go by their own names.
const NO_MAKER: [&str; 4] = ["DIY", "Generic", "Unbranded", "xiaozhi"];

/// No room for the QR codes of the WiFi setup and the sign-in: a 32 pixel OLED, a round glass
/// that cuts their corners (`crates/stationsim/tests/boards.rs` reads the code on every screen).
pub(crate) fn too_small(b: &Board) -> bool {
    b.screen.pixels[1] < if b.ui_profile() == Ok("round") { 240 } else { 64 }
}

/// The maker and the board's name.
pub(crate) fn name(b: &Board) -> String {
    let (maker, name) = (b.board.vendor.as_str(), b.station.name.as_str());
    if NO_MAKER.contains(&maker) || name.to_lowercase().starts_with(&maker.to_lowercase()) {
        name.into()
    } else {
        format!("{maker} {name}")
    }
}

pub(crate) fn controls(b: &Board) -> String {
    let keys = match b.keys_class() {
        "Abc" => "3 keys",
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

/// As `BoardCaps::duplex_calls`: full duplex needs the speaker's signal as a reference.
fn full_duplex(b: &Board) -> bool {
    let a = &b.audio;
    a.duplex.as_deref() == Some("full")
        && matches!(a.echo_ref.as_deref(), Some("codec-internal" | "board-loopback"))
}

/// The models of the display, the touch panel and the audio parts, in that order.
fn parts(b: &Board) -> String {
    let mut out: Vec<String> = Vec::new();
    for kinds in [&["display"][..], &["touch"], &["codec"], &["adc", "i2s-mic", "pdm-mic"], &["amp"]] {
        for p in b.part.values() {
            let model = p.chip.to_uppercase();
            // (a part without a model of its own says nothing here)
            let generic = matches!(p.chip.as_str(), "i2s_amp" | "i2s_mic" | "pdm_mic" | "microphone");
            if !generic && chip_kind(&p.chip).is_some_and(|k| kinds.contains(&k)) && !out.contains(&model) {
                out.push(model);
            }
        }
    }
    out.join(", ")
}

fn row(b: &Board) -> String {
    let (sc, chip) = (&b.screen, &b.chip);
    let ui = UIS.iter().find(|u| Ok(u.0) == b.ui_profile()).map_or("", |u| u.1);
    let id = &b.station.id;
    format!(
        "| [{}]({}){} | {} | {ui} | {}×{} | {} | {} | {} | {}/{}&nbsp;MB | [`{id}`](../boards/{id}/board.toml) | {} |\n",
        name(b),
        b.board.url,
        b.board.limit.as_ref().map_or(String::new(), |l| format!("<br>{l}")),
        if b.board.verified.as_deref() == Some("hardware") { "**hardware**" } else { "emulator" },
        sc.pixels[0] * sc.scale,
        sc.pixels[1] * sc.scale,
        controls(b),
        if full_duplex(b) { "duplex" } else { "in&nbsp;turns" },
        match chip.soc.as_str() {
            "esp32" => "ESP32",
            "esp32p4" => "ESP32\u{2011}P4",
            _ => "ESP32\u{2011}S3",
        },
        chip.flash_mb,
        chip.psram_mb,
        parts(b),
    )
}

/// `docs/catalog.md`.
pub fn page(boards: &[(String, Board)]) -> String {
    let (small, mut usable): (Vec<&Board>, Vec<&Board>) = boards.iter().map(|(_, b)| b).partition(|b| too_small(b));
    usable.sort_by_key(|b| name(b).to_lowercase());
    let hardware = usable.iter().filter(|b| b.board.verified.as_deref() == Some("hardware")).count();
    let mut s = format!(
        "<!-- Written by tools/boarddesc from boards/*/board.toml: cd tools/boarddesc && cargo run --example list -->\n\
         # Boards\n\n\
         {} boards: {hardware} tested on hardware, {} in the emulator. Every one has a screen, a microphone\n\
         and a speaker, and runs the same station: chats, calls, dictation, \"Hey Grok\", apps.\n\n\
         To install, open [flash.microstation.ai](https://flash.microstation.ai), which lists the boards of\n\
         each release, or [build and flash](install/other-boards.md) any board yourself.\n\n\
         ## All boards\n\n\
         | Board{} | Tested | UI | Screen | Controls | Calls | Chip | Memory | Id | Display, touch, audio{} |\n\
         | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |\n",
        usable.len(),
        usable.len() - hardware,
        // (GitHub squeezes a wide table's columns to their longest word: these hold a line)
        "&nbsp;".repeat(44),
        "&nbsp;".repeat(36),
    );
    for b in &usable {
        s.push_str(&row(b));
    }
    s.push_str(
        "\n- **Calls:** *duplex*: you can talk over the bot; *in turns*: the microphone waits while the bot\n  \
         speaks, a tap or a key interrupts it.\n\
         - **Memory:** flash / PSRAM.\n\
         - **Id:** what `firmware/build.sh` and the flash call the board. Boards with one chip and UI share\n  \
         one [firmware image](decisions/shared-images.md).\n\
         - The ESP32-P4 boards need chip revision v3.\n\n\
         ## How a board is tested\n\n\
         | | Emulator | Hardware |\n| --- | --- | --- |\n\
         | Where | [m5emu](https://github.com/exa-pub/m5emu) with a model of the board, in CI | the board itself, before a release |\n\
         | Wiring | compared with m5emu's model | the real one |\n\
         | Start | boots, the chips it uses answer | boots, no panic or watchdog restart |\n\
         | Screen | the first screen is drawn and stays | the main screens, compared with the simulator's |\n\
         | Controls | a key, the knob or the touch panel reacts | menus, chats and settings |\n\
         | Sound | the microphone hears a tone, the speaker plays, the echo reference carries it | calls with a bot, interrupted by voice or tap |\n\
         | Network | not board by board: sign-in, chats and calls run on a few | WiFi, sign-in, chats, an update over the air |\n\n\
         The emulator cannot show what only the board has: a picture mounted the other way round, sound too\n\
         quiet or too loud, a weak supply, radio trouble. If you have one of these boards, please\n\
         [tell us how it went](https://github.com/exa-pub/microstation/issues).\n\n\
         ## The UIs\n\n| UI | Boards | Made for |\n| --- | --- | --- |\n",
    );
    for (profile, ui, about) in UIS {
        let n = usable.iter().filter(|b| b.ui_profile() == Ok(profile)).count();
        let _ = writeln!(s, "| {ui} | {n} | {about} |");
    }
    s.push_str(
        "\nWhy there are five: [ui-profiles.md](decisions/ui-profiles.md).\n\n\
         ## Not usable yet\n\n\
         These screens are too small for the QR codes of the WiFi setup and the sign-in:\n\n\
         | Board | Screen | Id |\n| --- | --- | --- |\n",
    );
    for b in small {
        let ([w, h], id) = (b.screen.pixels, &b.station.id);
        let _ = writeln!(s, "| [{}]({}) | {w}×{h} | [`{id}`](../boards/{id}/board.toml) |", name(b), b.board.url);
    }
    s
}

/// `readme` with the number of boards between its markers brought up to date.
pub fn readme(readme: &str, boards: &[(String, Board)]) -> Result<String, String> {
    let (head, rest) = readme.split_once(BEGIN).ok_or(format!("README.md: no {BEGIN:?}"))?;
    let (_, tail) = rest.split_once(END).ok_or(format!("README.md: no {END:?}"))?;
    let n = boards.iter().filter(|(_, b)| !too_small(b)).count();
    Ok(format!("{head}{BEGIN}{n}{END}{tail}"))
}

/// The two files below the repository's `root` as they should be: (path, text).
pub fn files(root: &Path) -> Result<[(&'static str, String); 2], String> {
    let boards = crate::all(&root.join("boards"))?;
    let old = std::fs::read_to_string(root.join("README.md")).map_err(|e| format!("README.md: {e}"))?;
    Ok([("docs/catalog.md", page(&boards)), ("README.md", readme(&old, &boards)?)])
}
