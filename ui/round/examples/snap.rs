//! Renders every scene to `snapshots/` and the contact sheets (fifteen screens a size) to
//! `.target/ui-shots/round/`.
//!
//!     cargo run --example snap
//!
//! `tests/snapshots.rs` compares against the PNGs written here.

#[path = "../devkit/mod.rs"]
mod devkit;

use devkit::*;
use uifocus::scenes::{MORE, SCENES};

const MORE_ON: &[&str] = &["240-key", "466"];

/// The sheets show a screen as its glass does: what lies outside the circle is greyed out.
fn glass(d: usize, mut rgb: Vec<u8>) -> Vec<u8> {
    let r = d as i64 / 2;
    for y in 0..d as i64 {
        for x in 0..d as i64 {
            let (dx, dy) = (2 * x + 1 - 2 * r, 2 * y + 1 - 2 * r);
            if dx * dx + dy * dy > 4 * r * r {
                let i = ((y * d as i64 + x) * 3) as usize;
                rgb[i..i + 3].copy_from_slice(&[0x30, 0x30, 0x30]);
            }
        }
    }
    rgb
}

fn main() {
    for (dir, desc) in boards() {
        let mut shots = Vec::new();
        let mut extra = Vec::new();
        let more = if MORE_ON.contains(&dir) { MORE } else { &[] };
        for scene in SCENES.iter().chain(more) {
            let sim = Sim::scene(desc, scene, false);
            let rgb = glass(sim.fb.w, sim.fb.rgb());
            write_png(
                &snapshot_dir().join(dir).join(format!("{}.png", scene.name)),
                sim.fb.w,
                sim.fb.h,
                &sim.fb.rgb(),
            );
            if SCENES.iter().any(|s| s.name == scene.name) {
                shots.push((scene.name, rgb));
            } else {
                extra.push((scene.name, rgb));
            }
        }
        let (w, h) = (desc.width as usize, desc.height as usize);
        let cols = if w >= 400 { 3 } else { 4 };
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
