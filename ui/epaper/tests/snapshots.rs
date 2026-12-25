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
    for glass in [(400, 300), (400, 240), (296, 128)].map(|(w, h)| ui_epaper::Glass::new(w, h)) {
        for scene in SCENES {
            let fb = render_on(scene, glass);
            assert!(
                fb.px.iter().all(|&p| p == 0 || p == 0xFFFF),
                "{} on {}x{}: grey, colour or unpainted pixel",
                scene.name,
                glass.w,
                glass.h
            );
        }
    }
}

/// What reaches the board's framebuffer (`Paper::frame`, in runs of one colour) is the picture
/// drawn directly, around an app's area; and so it is after a change from another picture.
#[test]
fn a_frame_is_the_picture() {
    for glass in [(200, 200), (400, 240), (296, 128)].map(|(w, h)| ui_epaper::Glass::new(w, h)) {
        for (scene, next) in SCENES.iter().zip(SCENES.iter().skip(1)) {
            let mut fb = Fb::new(glass.w as usize, glass.h as usize);
            let mut p = (scene.build)().into_glass(glass);
            p.frame(&mut fb);
            p.screen = (next.build)().screen;
            p.frame(&mut fb);
            let mut want = Fb::new(glass.w as usize, glass.h as usize);
            p.render(&mut want).unwrap();
            let app = p.app_area();
            for (i, (a, b)) in fb.px.iter().zip(&want.px).enumerate() {
                let (x, y) = (i as i32 % glass.w, i as i32 / glass.w);
                let apps = app.is_some_and(|r| r.contains(x, y));
                assert!(apps || a == b, "{}: {x},{y}", scene.name);
            }
        }
    }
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
