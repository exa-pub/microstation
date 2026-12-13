//! Every scene on every board: rendered through the public contract,
//! compared pixel-exactly with the checked-in PNG, and — after every single
//! event of the script — checked for "incremental render == full repaint".
//!
//! Regenerate the PNGs with `cargo run --example snap` after an intended
//! visual change.

#[path = "../devkit/mod.rs"]
mod devkit;

use devkit::scenes::{build, SCENES};
use devkit::*;

#[test]
fn scenes_match_snapshots_and_render_incrementally() {
    let mut failures = Vec::new();
    for (dir, desc, set) in boards() {
        for scene in SCENES.iter().filter(|s| set.has(s)) {
            let sim = build(scene, desc, true);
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
    // The framebuffer starts magenta; nothing of it may survive a render.
    for (dir, desc, set) in boards() {
        for scene in SCENES.iter().filter(|s| set.has(s)) {
            let sim = build(scene, desc, false);
            assert!(
                !sim.fb.px.contains(&0xF81F),
                "{dir}/{}: unpainted pixels",
                scene.name
            );
        }
    }
}
