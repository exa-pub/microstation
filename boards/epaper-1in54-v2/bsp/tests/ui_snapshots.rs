//! The e-paper frontend's own snapshots through the 1-bit conversion.
//!
//! `boards/epaper-1in54-v2/ui/snapshots/*.png` are what the frontend draws for the 200×200
//! mono board.
//! The frontend crate is not linked; its pictures are read as files. A missing directory, an
//! empty one or a picture that is not a 200×200 PNG fails the tests.
//!
//! What is checked: the paper theme only uses pure black and white, so the conversion must be
//! lossless for these screens — and identical under the dithered modes, which is what allows a
//! dithered mode to stay switched on for pictures without touching text. `cargo run --example
//! contact_sheet` writes the converted screens to `.target/artifacts/epaper-1in54-v2-bsp-contact-sheet.png`.

mod common;

use epaper_1in54_v2_bsp::convert::{pack_window, Mono, Rotation, Window, FRAME_BYTES};
use epaper_1in54_v2_bsp::panel::{Panel, PanelConfig};
use epaper_1in54_v2_bsp::Words;
use common::{block_on, read_png_rgb, rgb565, Sim};

fn snapshots() -> Vec<(String, Vec<u16>)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../ui/snapshots");
    let rd = std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    let mut out = Vec::new();
    for e in rd {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        // (`*.new.png`, `*.actual.png`: candidates of a failed snapshot test, not approved)
        let Some(name) = name.strip_suffix(".png").filter(|n| !n.contains('.')) else {
            continue;
        };
        match read_png_rgb(&p) {
            Some((200, 200, px)) => {
                out.push((name.to_owned(), px.iter().map(|c| rgb565(*c)).collect()));
            }
            Some((w, h, _)) => panic!("{name}.png is {w}×{h}, not 200×200"),
            None => panic!("{name}.png is not a readable PNG"),
        }
    }
    assert!(!out.is_empty(), "no snapshots in {}", dir.display());
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn convert(px: &[u16], mono: Mono) -> Vec<u8> {
    let view = Words::new(px, 200, 200).unwrap();
    let mut bits = vec![0u8; FRAME_BYTES];
    pack_window(&view, Rotation::R0, mono, Window::FULL, &mut bits);
    bits
}

#[test]
fn ui_screens_are_lossless_and_unaffected_by_dithering() {
    let shots = snapshots();
    let mut grey_screens = Vec::new();
    for (name, px) in &shots {
        let grey = px.iter().filter(|p| **p != 0x0000 && **p != 0xFFFF).count();
        let threshold = convert(px, Mono::UI);
        // lossless: every black pixel is 0, every white pixel is 1
        for (i, p) in px.iter().enumerate() {
            let bit = threshold[i / 200 * 25 + (i % 200) / 8] & (0x80 >> (i % 200 % 8)) != 0;
            match *p {
                0x0000 => assert!(!bit, "{name}: black pixel {i} became white"),
                0xFFFF => assert!(bit, "{name}: white pixel {i} became black"),
                _ => {}
            }
        }
        if grey == 0 {
            for mono in [Mono::Bayer2, Mono::Bayer4, Mono::Bayer8] {
                assert_eq!(convert(px, mono), threshold, "{name} under {mono:?}");
            }
        } else {
            grey_screens.push((name.clone(), grey));
        }
    }
    println!(
        "{} UI screens checked; with non-black/white pixels: {:?}",
        shots.len(),
        grey_screens
    );
}

#[test]
fn walking_through_the_ui_screens_on_the_simulated_panel() {
    // Screen after screen as full-frame "dirty" flushes (a key press that changes the whole
    // screen): the glass must show each one, and the policy mixes in its full refreshes.
    let shots = snapshots();
    let sim = Sim::new();
    let mut panel = Panel::new(
        sim.spi(),
        sim.dc(),
        sim.rst(),
        sim.busy(),
        sim.delay(),
        PanelConfig::default(),
    );
    let mut total_ms = 0u64;
    for (name, px) in &shots {
        let view = Words::new(px, 200, 200).unwrap();
        let rep = block_on(panel.flush(&view, [(0, 0, 200, 200)], sim.now_ms())).unwrap();
        total_ms += rep.total_ms as u64;
        assert_eq!(sim.glass_bytes(), convert(px, Mono::Bayer4), "{name}");
        sim.advance_ms(1_500); // the user looks at the screen
    }
    sim.assert_clean();
    let (partials, fulls) = panel.policy().totals();
    assert_eq!(partials + fulls, shots.len() as u32);
    assert!(fulls >= 1);
    println!(
        "{} screens: {partials} partial + {fulls} full refreshes, {} ms of refresh in total (model)",
        shots.len(),
        total_ms
    );
}
