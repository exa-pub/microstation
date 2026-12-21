//! Renders every scene to `snapshots/` and the contact sheets (fifteen screens a size) to
//! `.target/ui-shots/compact/`.
//!
//!     cargo run --example snap
//!
//! `tests/snapshots.rs` compares against the PNGs written here.

#[path = "../devkit/mod.rs"]
mod devkit;

use devkit::*;
use uifocus::scenes::{MORE, SCENES};

const MORE_ON: &[&str] = &["128x128", "240x240", "160x80"];
/// The sizes the buttons card is kept for with every key count.
const KEYS_ON: &[&str] = &["128x128", "160x80"];

fn main() {
    for (dir, desc) in boards() {
        let mut shots = Vec::new();
        let mut extra = Vec::new();
        let more = if MORE_ON.contains(&dir) { MORE } else { &[] };
        let mut all: Vec<(String, Sim)> = SCENES
            .iter()
            .chain(more)
            .map(|scene| (String::from(scene.name), Sim::scene(desc, scene, false)))
            .collect();
        if KEYS_ON.contains(&dir) {
            all.extend(buttons_cards(desc));
        }
        for (name, sim) in &all {
            let rgb = sim.fb.rgb();
            write_png(
                &snapshot_dir().join(dir).join(format!("{name}.png")),
                sim.fb.w,
                sim.fb.h,
                &rgb,
            );
            if SCENES.iter().any(|s| s.name == name) {
                shots.push((name.as_str(), rgb));
            } else {
                extra.push((name.as_str(), rgb));
            }
        }
        let (w, h) = (desc.width as usize, desc.height as usize);
        let cols = if w >= 240 { 4 } else { 5 };
        let sheet = contact_sheet(&shots, w, h, cols);
        let out = shots_dir().join(format!("{dir}.png"));
        write_png(&out, sheet.0, sheet.1, &sheet.2);
        println!("{dir}: {} screens, {}", shots.len(), out.display());
        if !extra.is_empty() {
            let sheet = contact_sheet(&extra, w, h, cols);
            write_png(
                &shots_dir().join(format!("more/{dir}.png")),
                sheet.0,
                sheet.1,
                &sheet.2,
            );
        }
    }
}
