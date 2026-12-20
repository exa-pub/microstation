//! Renders every scene to `snapshots/` and builds the contact sheets.
//!
//!     cargo run --example snap            # write PNGs + contact sheets
//!
//! `tests/snapshots.rs` compares against the PNGs written here.

#[path = "../devkit/mod.rs"]
mod devkit;

use devkit::scenes::{build, SCENES};
use devkit::*;
use uikit::{Avatar, AvatarColor, AvatarShape};

/// Ours next to theirs: every avatar shape as the UI draws it (64 px and,
/// enlarged for viewing, 32 px) beside the desktop app's own rendering, on
/// both themes; plus all sizes, the mark and the logo.
/// `.target/artifacts/ui-avatars.png`; the desktop app's renderings are read from
/// `.target/artifacts/refs/desktop/avatars` when present.
fn avatar_sheet() {
    use uikit::text::{label, Align};
    let refs = artifacts_dir().join("refs/desktop/avatars");
    let (cell_w, cell_h, cols) = (236usize, 92usize, 7usize);
    let rows = AvatarShape::ALL.len().div_ceil(cols);
    let band = 150;
    let mut sheet = Sheet::new(
        cols * cell_w + 8,
        rows * cell_h + 2 * band + 16,
        (0x12, 0x12, 0x12),
    );
    for (i, shape) in AvatarShape::ALL.iter().enumerate() {
        let (x, y) = (8 + (i % cols) * cell_w, 8 + (i / cols) * cell_h);
        // The reference file tells the colour.
        let file = std::fs::read_dir(&refs)
            .ok()
            .and_then(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with(&format!("{}-", shape.id())) && n.ends_with(".png"))
                    // Prefer a coloured sample over the black one.
                    .min_by_key(|n| (n.contains("black"), n.clone()))
            })
            .unwrap_or_default();
        let color = file
            .trim_end_matches(".png")
            .rsplit('-')
            .next()
            .and_then(AvatarColor::from_id)
            .unwrap_or(AvatarColor::Blue);
        let av = Avatar::Generated {
            shape: *shape,
            color,
        };
        sheet.draw(x, y, 150, cell_h - 6, &uikit::DARK, |c| {
            let bg = c.th.bg;
            uikit::avatar::paint(c, 0, 0, 64, &av, bg);
            uikit::avatar::paint(c, 70, 0, 32, &av, bg);
            uikit::avatar::paint(c, 106, 0, 24, &av, bg);
            uikit::avatar::paint(c, 132, 0, 16, &av, bg);
            label(
                c,
                uikit::Rect::new(0, 66, 150, 16),
                shape.id(),
                &uikit::font::SMALL,
                c.th.text_dim,
                bg,
                Align::Left,
            );
        });
        // Theirs, at the scale of our 64 px cell (their 192-unit view box
        // is 441.5 of the 472 px; ours shows 126 units in 64 px).
        if let Some(img) = read_png_rgb(&refs.join(&file), (0xFC, 0xFC, 0xFC)) {
            sheet.paste_all(&img, x + 152, y - 2, 76, 76);
        }
    }
    // Both themes: all shapes at list size, the mark and the logo.
    for (b, th) in [&uikit::DARK, &uikit::PAPER].into_iter().enumerate() {
        let y = 8 + rows * cell_h + b * band;
        let w = sheet.w - 16;
        sheet.draw(8, y, w, band - 8, th, |c| {
            let bg = c.th.bg;
            for (i, shape) in AvatarShape::ALL.iter().enumerate() {
                let color = AvatarColor::ALL[i % AvatarColor::ALL.len()];
                let av = Avatar::Generated {
                    shape: *shape,
                    color,
                };
                let x = 4 + i as i32 * 40;
                uikit::avatar::paint(c, x, 4, 32, &av, bg);
                uikit::avatar::paint(c, x + 4, 42, 24, &av, bg);
                uikit::avatar::paint(c, x + 8, 68, 16, &av, bg);
            }
            for (i, color) in AvatarColor::ALL.iter().enumerate() {
                let av = Avatar::Generated {
                    shape: AvatarShape::Blob,
                    color: *color,
                };
                uikit::avatar::paint(c, 4 + i as i32 * 40, 96, 32, &av, bg);
            }
            let lx = 26 * 40 + 20;
            uikit::icons::logo(c, lx, 6);
            for (i, size) in [48, 24, 16].into_iter().enumerate() {
                let x = lx + 84 + [0, 56, 88][i];
                uikit::icons::icon(c, x, 10, size, uikit::icons::Icon::Bot, c.th.text, bg);
            }
        });
    }
    sheet.save(&artifacts_dir().join("ui-avatars.png"));
}

/// The sheets show a screen as its glass does: what a rounded corner hides is greyed out.
fn glass(d: &uimodel::ScreenDesc, mut rgb: Vec<u8>) -> Vec<u8> {
    let (w, h, r) = (d.width as i64, d.height as i64, d.corner_radius as i64);
    for y in 0..h {
        for x in 0..w {
            // The distance to the nearest corner's centre, where inside a corner square.
            let dx = (r - x).max(x - (w - 1 - r)).max(0);
            let dy = (r - y).max(y - (h - 1 - r)).max(0);
            if r > 0 && dx * dx + dy * dy > r * r {
                let i = ((y * w + x) * 3) as usize;
                rgb[i..i + 3].copy_from_slice(&[0x30, 0x30, 0x30]);
            }
        }
    }
    rgb
}

fn main() {
    avatar_sheet();
    for (dir, desc, set) in boards() {
        let mut shots = Vec::new();
        for scene in SCENES.iter().filter(|s| set.has(s)) {
            let sim = build(scene, desc, false);
            let rgb = sim.fb.rgb();
            write_png(
                &snapshot_dir().join(dir).join(format!("{}.png", scene.name)),
                sim.fb.w,
                sim.fb.h,
                &rgb,
            );
            shots.push((scene.name, glass(&desc, rgb)));
        }
        let (w, h) = (desc.width as usize, desc.height as usize);
        let cols = if w >= 400 { 2 } else { 4 };
        let sheet = contact_sheet(&shots, w, h, cols);
        let name = if dir == "core2" {
            "ui-touch-rect-contact-sheet.png".to_string()
        } else {
            format!("ui-touch-rect-contact-sheet-{dir}.png")
        };
        let out = artifacts_dir().join(name);
        write_png(&out, sheet.0, sheet.1, &sheet.2);
        println!(
            "{dir}: {} scenes, sheet {}x{}",
            shots.len(),
            sheet.0,
            sheet.1
        );
        // Optional review sheets: groups of screens enlarged 2x.
        if let Ok(view) = std::env::var("UI_VIEW_DIR") {
            let per = if w >= 400 {
                2
            } else if w <= 200 {
                9
            } else {
                4
            };
            let cols = if w >= 400 {
                1
            } else if w <= 200 {
                3
            } else {
                2
            };
            for (i, group) in shots.chunks(per).enumerate() {
                let big: Vec<(&str, Vec<u8>)> = group
                    .iter()
                    .map(|(n, rgb)| (*n, upscale(w, h, rgb, 2)))
                    .collect();
                let g = contact_sheet(&big, w * 2, h * 2, cols);
                write_png(
                    &std::path::Path::new(&view).join(format!("{dir}-{i:02}.png")),
                    g.0,
                    g.1,
                    &g.2,
                );
            }
        }
    }
}
