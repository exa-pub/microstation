//! Golden pictures for the RGB565 → 1-bit conversion.
//!
//! `tests/golden/card_<mode>.png` hold the test card after each quantisation mode (white = 255,
//! black = 0). Regenerate with `BLESS=1 cargo test --test convert_golden` after an intended
//! change and look at the pictures.

mod common;

use epaper_1in54_v2_bsp::convert::{
    luma, pack_row, pack_window, Mono, Rotation, Window, FRAME_BYTES, ROW_BYTES,
};
use epaper_1in54_v2_bsp::Words;
use common::{read_png_rgb, test_card, write_png_gray};

fn golden_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn convert(px: &[u16], rotation: Rotation, mono: Mono) -> Vec<u8> {
    let view = Words::new(px, 200, 200).unwrap();
    let mut bits = vec![0u8; FRAME_BYTES];
    pack_window(&view, rotation, mono, Window::FULL, &mut bits);
    bits
}

fn to_gray(bits: &[u8]) -> Vec<u8> {
    (0..200 * 200)
        .map(|i| {
            let (x, y) = (i % 200, i / 200);
            if bits[y * 25 + x / 8] & (0x80 >> (x % 8)) != 0 {
                255
            } else {
                0
            }
        })
        .collect()
}

fn check(name: &str, bits: &[u8]) {
    let path = golden_dir().join(format!("{name}.png"));
    let gray = to_gray(bits);
    if std::env::var_os("BLESS").is_some() {
        std::fs::create_dir_all(golden_dir()).unwrap();
        write_png_gray(&path, 200, 200, &gray);
        return;
    }
    let (w, h, px) = read_png_rgb(&path)
        .unwrap_or_else(|| panic!("{} missing: run with BLESS=1", path.display()));
    assert_eq!((w, h), (200, 200));
    let want: Vec<u8> = px.iter().map(|p| p[0]).collect();
    let diff = gray.iter().zip(&want).filter(|(a, b)| a != b).count();
    assert_eq!(
        diff, 0,
        "{name}: {diff} pixels differ from the golden picture"
    );
}

#[test]
fn test_card_goldens() {
    let card = test_card();
    for (name, mono) in [
        ("card_threshold", Mono::UI),
        ("card_bayer2", Mono::Bayer2),
        ("card_bayer4", Mono::Bayer4),
        ("card_bayer8", Mono::Bayer8),
    ] {
        check(name, &convert(&card, Rotation::R0, mono));
    }
    check(
        "card_bayer4_r90",
        &convert(&card, Rotation::R90, Mono::Bayer4),
    );
}

#[test]
fn threshold_is_the_ui_rule_for_every_colour() {
    // uikit::Color::to_mono, restated: expand to 8 bits, (2R + 5G + B) / 8 >= 128
    for c in 0..=u16::MAX {
        let r = (c >> 11) as u32;
        let g = ((c >> 5) & 0x3F) as u32;
        let b = (c & 0x1F) as u32;
        let (r8, g8, b8) = (
            (r * 255 + 15) / 31,
            (g * 255 + 31) / 63,
            (b * 255 + 15) / 31,
        );
        let ui_white = (r8 * 2 + g8 * 5 + b8) / 8 >= 128;
        assert_eq!(Mono::UI.is_white(luma(c), 0, 0), ui_white, "{c:04x}");
    }
}

#[test]
fn dither_keeps_the_average_brightness() {
    // Each 8-pixel-wide column of the grey ramp, 40 rows high: the share of white pixels is the
    // grey level (within the granularity of the matrix).
    let card = test_card();
    for (mono, tolerance) in [
        (Mono::Bayer2, 0.14),
        (Mono::Bayer4, 0.06),
        (Mono::Bayer8, 0.05),
    ] {
        let bits = convert(&card, Rotation::R0, mono);
        for col in 0..25 {
            let mut white = 0u32;
            let mut level = 0u32;
            for y in 0..40 {
                white += bits[y * 25 + col].count_ones();
                for x in col * 8..col * 8 + 8 {
                    level += luma(card[y * 200 + x]) as u32;
                }
            }
            let got = white as f32 / 320.0;
            let want = level as f32 / (320.0 * 255.0);
            assert!(
                (got - want).abs() <= tolerance,
                "{mono:?} column {col}: {got} vs {want}"
            );
        }
    }
}

#[test]
fn pure_black_and_white_content_is_the_same_in_every_mode() {
    // the line patterns and solid blocks at the bottom of the card (rows 150..200)
    let card = test_card();
    let reference = convert(&card, Rotation::R0, Mono::UI);
    for mono in [Mono::Bayer2, Mono::Bayer4, Mono::Bayer8] {
        let bits = convert(&card, Rotation::R0, mono);
        assert_eq!(bits[150 * 25..], reference[150 * 25..], "{mono:?}");
    }
    // and the patterns survive exactly: 1 px stripes are 0b01010101
    assert_eq!(reference[160 * 25], 0x55);
    assert_eq!(reference[160 * 25 + 16], 0x00); // solid black block
    assert_eq!(reference[160 * 25 + 22], 0xFF); // solid white block
}

#[test]
fn a_window_converted_alone_equals_the_cut_out_of_the_frame() {
    // what partial updates rely on: the dither pattern does not depend on the window
    let card = test_card();
    let view = Words::new(&card, 200, 200).unwrap();
    for rotation in [Rotation::R0, Rotation::R90, Rotation::R180, Rotation::R270] {
        for mono in [Mono::UI, Mono::Bayer4, Mono::Bayer8] {
            let whole = convert(&card, rotation, mono);
            for w in [
                Window {
                    xb0: 0,
                    xb1: 24,
                    y0: 0,
                    y1: 199,
                },
                Window {
                    xb0: 3,
                    xb1: 3,
                    y0: 17,
                    y1: 17,
                },
                Window {
                    xb0: 10,
                    xb1: 20,
                    y0: 60,
                    y1: 140,
                },
                Window {
                    xb0: 24,
                    xb1: 24,
                    y0: 199,
                    y1: 199,
                },
            ] {
                let mut part = vec![0u8; w.bytes()];
                pack_window(&view, rotation, mono, w, &mut part);
                for (r, row) in part.chunks(w.row_bytes()).enumerate() {
                    let y = w.y0 as usize + r;
                    let from = y * ROW_BYTES + w.xb0 as usize;
                    assert_eq!(
                        row,
                        &whole[from..from + w.row_bytes()],
                        "{rotation:?} {mono:?} {w:?}"
                    );
                    // and row by row, as the driver does it
                    let mut one = vec![0u8; w.row_bytes()];
                    pack_row(&view, rotation, mono, y as u16, w.xb0 as usize, &mut one);
                    assert_eq!(one, row);
                }
            }
        }
    }
}

#[test]
fn rotation_turns_the_picture() {
    let card = test_card();
    let r0 = convert(&card, Rotation::R0, Mono::UI);
    let bit = |bits: &[u8], x: usize, y: usize| bits[y * 25 + x / 8] & (0x80 >> (x % 8)) != 0;
    for (rotation, map) in [
        (
            Rotation::R90,
            (|x, y| (199 - y, x)) as fn(usize, usize) -> (usize, usize),
        ),
        (Rotation::R180, |x, y| (199 - x, 199 - y)),
        (Rotation::R270, |x, y| (y, 199 - x)),
    ] {
        let turned = convert(&card, rotation, Mono::UI);
        for y in 0..200 {
            for x in 0..200 {
                let (px, py) = map(x, y);
                assert_eq!(
                    bit(&turned, px, py),
                    bit(&r0, x, y),
                    "{rotation:?} ({x}, {y})"
                );
            }
        }
    }
}
