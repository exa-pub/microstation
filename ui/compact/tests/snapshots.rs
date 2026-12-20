//! Every scene on every size: rendered through the contract, compared pixel-exactly with the
//! checked-in PNG, and after every event checked for "what was drawn == a full repaint".
//!
//! Regenerate the PNGs with `cargo run --example snap` after an intended visual change.

#[path = "../devkit/mod.rs"]
mod devkit;

use devkit::*;
use uifocus::scenes::{MORE, SCENES};

/// The sizes the extra states are kept for.
const MORE_ON: &[&str] = &["128x128", "240x240", "160x80"];

#[test]
fn scenes_match_snapshots_and_render_incrementally() {
    let mut failures = Vec::new();
    for (dir, desc) in boards() {
        let more = if MORE_ON.contains(&dir) { MORE } else { &[] };
        for scene in SCENES.iter().chain(more) {
            let sim = Sim::scene(desc, scene, true);
            let rgb = sim.fb.rgb();
            let path = snapshot_dir().join(dir).join(format!("{}.png", scene.name));
            match read_png(&path) {
                Some((w, h, want)) if w == sim.fb.w && h == sim.fb.h && want == rgb => {}
                _ => {
                    write_png(&path.with_extension("new.png"), sim.fb.w, sim.fb.h, &rgb);
                    failures.push(format!("{dir}/{}", scene.name));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "snapshots differ (see *.new.png; run `cargo run --example snap` to accept): {failures:?}"
    );
}

#[test]
fn no_scene_leaves_unpainted_pixels() {
    for (dir, desc) in boards() {
        for scene in SCENES.iter().chain(MORE) {
            let sim = Sim::scene(desc, scene, false);
            assert!(
                !sim.fb.px.contains(&0xF81F),
                "{dir}/{}: unpainted pixels",
                scene.name
            );
        }
    }
}
