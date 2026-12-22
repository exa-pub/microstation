//! Every scene on every size: rendered through the contract, compared pixel-exactly with the
//! checked-in PNG, and after every event checked for "what was drawn == a full repaint".
//!
//! Regenerate the PNGs with `cargo run --example snap` after an intended visual change.

#[path = "../devkit/mod.rs"]
mod devkit;

use devkit::*;
use uifocus::scenes::{Driver, MORE, SCENES};
use uifocus::Intent;
use uimodel::{Event, Keys, Route, ScreenDesc};

/// The sizes the extra states are kept for.
const MORE_ON: &[&str] = &["128x64", "128x32"];
/// The sizes the buttons card is kept for with every key count.
const KEYS_ON: &[&str] = &["128x64", "128x32"];

#[test]
fn scenes_match_snapshots_and_render_incrementally() {
    let mut failures = Vec::new();
    for (dir, desc) in boards() {
        let more = if MORE_ON.contains(&dir) { MORE } else { &[] };
        let mut shots: Vec<(String, Sim)> = SCENES
            .iter()
            .chain(more)
            .map(|scene| (String::from(scene.name), Sim::scene(desc, scene, true)))
            .collect();
        if KEYS_ON.contains(&dir) {
            shots.extend(buttons_cards(desc));
        }
        for (name, sim) in shots {
            let rgb = sim.fb.rgb();
            let path = snapshot_dir().join(dir).join(format!("{name}.png"));
            match read_png(&path) {
                Some((w, h, want)) if w == sim.fb.w && h == sim.fb.h && want == rgb => {}
                _ => {
                    write_png(&path.with_extension("new.png"), sim.fb.w, sim.fb.h, &rgb);
                    failures.push(format!("{dir}/{name}"));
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

#[test]
fn the_buttons_card_shows_every_key_whole() {
    for (dir, desc) in boards() {
        for keys in [Keys::One, Keys::Two, Keys::Three, Keys::Knob] {
            let mut sim = Sim::new(ScreenDesc { keys, ..desc }, false);
            sim.ev(Event::Go(Route::Wifi));
            for page in 0..sim.ui.core.buttons_pages {
                if page > 0 {
                    sim.intent(Intent::Next);
                }
                let mut t = Texts::default();
                sim.ui.draw(&mut t);
                for run in &t.0 {
                    assert!(
                        !run.clipped && !run.text.ends_with('…'),
                        "{dir} {keys:?} page {}: {run:?}",
                        page + 1
                    );
                }
            }
        }
    }
}

#[test]
fn a_chat_scrolls_by_whole_lines() {
    use uimodel::{ChatRow, ChatUpdate, Model, RowKind};
    let row = |id, kind, text: &str| ChatRow {
        id,
        kind,
        text: text.into(),
        pending: false,
    };
    let rows = vec![
        row(1, RowKind::Notice, "Today 4:11 AM"),
        row(2, RowKind::User, "Water the plants"),
        row(
            3,
            RowKind::Bot,
            "# Plants\n\nNoted:\n- ficus\n- fern\n\n---\n\n```\nwater 2\n```\nThat is all.",
        ),
        row(4, RowKind::File, "clock.wasm\n12 KB"),
        row(5, RowKind::Bot, "Noted.\n\nFriday at nine.\n\nThat is all."),
        row(6, RowKind::Call, "Voice chat · 12 min"),
    ];
    for (dir, desc) in boards() {
        // the newest end after every row, then every page up to the first
        let mut sims = Vec::new();
        for n in 1..=rows.len() {
            let mut sim = Sim::new(desc, false);
            sim.ev(Event::Go(Route::Chat));
            sim.ev(Event::Model(Model::Chat(ChatUpdate::Open {
                bot: 1,
                session: 7,
                title: "Grok".into(),
                rows: rows[..n].to_vec(),
                more_older: false,
            })));
            sims.push(sim);
        }
        let mut sim = sims[rows.len() - 1].clone();
        for _ in 0..40 {
            sim.intent(Intent::Prev);
            sims.push(sim.clone());
        }
        let mut seen = String::new();
        for sim in &sims {
            let mut t = Texts::default();
            sim.ui.draw(&mut t);
            for (i, run) in t.0.iter().enumerate() {
                assert!(!run.clipped, "{dir}: {run:?} is cut");
                assert_eq!(run.rect.y % 16, 0, "{dir}: {run:?} is off the rows");
                let over = t.0[..i].iter().find(|r| r.rect.intersects(&run.rect));
                assert_eq!(over, None, "{dir}: drawn over by {run:?}");
                seen.push_str(&run.text);
            }
        }
        for text in [
            "Plants",
            "fern",
            "water 2",
            "12 KB",
            "Friday at nine.",
            "12 min",
        ] {
            assert!(seen.contains(text), "{dir}: {text:?} was never shown");
        }
    }
}

#[test]
fn every_pixel_is_black_or_white() {
    for (dir, desc) in boards() {
        for scene in SCENES.iter().chain(MORE) {
            let sim = Sim::scene(desc, scene, false);
            assert!(
                sim.fb.px.iter().all(|&p| p == 0 || p == 0xFFFF),
                "{dir}/{}: grey or colour on a 1-bit screen",
                scene.name
            );
        }
    }
}
