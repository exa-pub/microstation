//! Renders the UI's e-paper screens through this crate's 1-bit conversion into one PNG: what the
//! panel will show, as far as a host can tell.
//!
//!     cargo run --example contact_sheet [-- <snapshot dir> <output.png>]
//!
//! Input: the 200×200 PNG snapshots of the board's screens
//! (`boards/epaper-1in54-v2/ui/snapshots/*.png`).
//! The frontend crate is not linked: its snapshots are read as files, so this tool keeps working
//! while the frontend changes.
//!
//! Output (default `.target/artifacts/epaper-1in54-v2-bsp-contact-sheet.png` in the repository): for every screen the picture
//! after `Mono::Bayer4` (the crate's default), in a grid; below, a test card (grey ramps, colour
//! bars, a photo-like gradient) under all four quantisation modes.

#[path = "../tests/common/mod.rs"]
mod common;

use std::path::{Path, PathBuf};

use epaper_1in54_v2_bsp::convert::{pack_window, Mono, Rotation, Window, FRAME_BYTES};
use epaper_1in54_v2_bsp::Words;

const CELL: usize = 200;
const GAP: usize = 6;
const COLS: usize = 6;
const BG: u8 = 0x70;

fn mono_of(rgb565: &[u16], mono: Mono) -> Vec<u8> {
    let view = Words::new(rgb565, 200, 200).unwrap();
    let mut bits = vec![0u8; FRAME_BYTES];
    pack_window(&view, Rotation::R0, mono, Window::FULL, &mut bits);
    bits
}

fn blit(sheet: &mut [u8], sheet_w: usize, x0: usize, y0: usize, bits: &[u8]) {
    for y in 0..200 {
        for x in 0..200 {
            let white = bits[y * 25 + x / 8] & (0x80 >> (x % 8)) != 0;
            sheet[(y0 + y) * sheet_w + x0 + x] = if white { 0xFF } else { 0x00 };
        }
    }
}

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let mut args = std::env::args().skip(1);
    let dir = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("boards/epaper-1in54-v2/ui/snapshots"));
    let out = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join(".target/artifacts/epaper-1in54-v2-bsp-contact-sheet.png"));
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }

    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    files.retain(|p| p.extension().is_some_and(|e| e == "png"));
    files.sort();
    let mut screens = Vec::new();
    for f in &files {
        match common::read_png_rgb(f) {
            Some((200, 200, px)) => {
                screens.push(px.iter().map(|c| common::rgb565(*c)).collect::<Vec<u16>>())
            }
            _ => eprintln!("skipping {} (not a 200x200 RGB PNG)", f.display()),
        }
    }
    let card = common::test_card();
    let modes = [Mono::UI, Mono::Bayer2, Mono::Bayer4, Mono::Bayer8];

    let rows = screens.len().div_ceil(COLS);
    let sheet_w = GAP + COLS * (CELL + GAP);
    let sheet_h = GAP + (rows + 1) * (CELL + GAP);
    let mut sheet = vec![BG; sheet_w * sheet_h];
    for (i, s) in screens.iter().enumerate() {
        let (x, y) = (
            GAP + (i % COLS) * (CELL + GAP),
            GAP + (i / COLS) * (CELL + GAP),
        );
        blit(&mut sheet, sheet_w, x, y, &mono_of(s, Mono::default()));
    }
    for (i, m) in modes.iter().enumerate() {
        let (x, y) = (GAP + i * (CELL + GAP), GAP + rows * (CELL + GAP));
        blit(&mut sheet, sheet_w, x, y, &mono_of(&card, *m));
    }
    common::write_png_gray(&out, sheet_w as u32, sheet_h as u32, &sheet);
    println!(
        "{} screens from {} + test card (threshold, Bayer 2/4/8) -> {}",
        screens.len(),
        dir.display(),
        out.display()
    );
}
