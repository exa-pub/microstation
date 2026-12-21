//! Every scene of `tests/scenes` rendered at 200x200 and compared pixel-exactly with its
//! 1-bit PNG in `snapshots/`; on the other glasses, every pixel painted. Regenerate after an intended change with
//! `cargo run --example snap` (it also writes the contact sheets).

mod scenes;

use scenes::*;

#[test]
fn scenes_match_snapshots() {
    let mut failures = Vec::new();
    for scene in SCENES {
        let fb = render(scene);
        let gray = fb.gray();
        let path = snapshot_dir().join(format!("{}.png", scene.name));
        match read_png_1bit(&path) {
            Some((w, h, want)) if w == fb.w && h == fb.h && want == gray => {}
            _ => {
                write_png_1bit(&path.with_extension("new.png"), fb.w, fb.h, &gray);
                failures.push(scene.name);
            }
        }
    }
    assert!(
        failures.is_empty(),
        "snapshots differ (see *.new.png; `cargo run --example snap` accepts them): {failures:?}"
    );
}

#[test]
fn only_black_and_white_and_every_pixel_painted() {
    for scene in SCENES {
        let fb = render(scene);
        assert!(
            fb.px.iter().all(|&p| p == 0 || p == 0xFFFF),
            "{}: grey, colour or unpainted pixel",
            scene.name
        );
    }
}

/// The other boards' glasses (`cargo run --example snap -- glass` draws their contact sheets).
#[test]
fn every_scene_paints_every_pixel_on_the_other_glasses() {
    fn on<G: ui_epaper::Glass>() {
        for scene in SCENES {
            let fb = render_on::<G>(scene);
            assert!(
                fb.px.iter().all(|&p| p == 0 || p == 0xFFFF),
                "{} on {}x{}: grey, colour or unpainted pixel",
                scene.name,
                G::W,
                G::H
            );
        }
    }
    on::<ui_epaper::Size<400, 300>>();
    on::<ui_epaper::Size<400, 240>>();
    on::<ui_epaper::Size<296, 128>>();
}

#[test]
fn no_text_is_cut_by_a_clip() {
    // Lines may end in "…" by design. A clip may take at most 2 px of a line box (its empty
    // padding above the capitals), never ink.
    let mut cut = Vec::new();
    for scene in SCENES {
        for run in texts(scene) {
            let lh = uikit::font::ALL
                .iter()
                .find(|(n, _)| *n == run.face)
                .unwrap()
                .1
                .line_height();
            let r = run.rect;
            if run.clipped && lh - r.h > 2 || r.x < 0 || r.right() > 200 || r.bottom() > 200 {
                cut.push(format!("{}: {:?} at {r:?}", scene.name, run.text));
            }
        }
    }
    assert!(cut.is_empty(), "text cut off:\n{}", cut.join("\n"));
}

#[test]
fn scene_names_are_unique() {
    let mut names: Vec<_> = SCENES.iter().map(|s| s.name).collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), SCENES.len());
}
