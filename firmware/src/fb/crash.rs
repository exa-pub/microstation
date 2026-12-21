//! The crash screen's picture, drawn by the board's `crash_screen` from the panic handler.
use embedded_graphics_core::{draw_target::DrawTarget, pixelcolor::Rgb565};
use uikit::{
    Color, Rect,
    canvas::{Canvas, Target},
    font::{BOLD, MONO, SMALL},
    text::{Colors, Para, draw_para, draw_str},
};

/// Paint the crash picture into any target (the board calls this once per band).
#[cfg_attr(board_display = "light", allow(dead_code))]
pub fn draw_crash_text<D: DrawTarget<Color = Rgb565>>(target: &mut D, title: &str, text: &str) {
    let size = target.bounding_box().size;
    let full = Rect::new(0, 0, size.width as i32, size.height as i32);
    let bg = Color::hex(0x5A0F14);
    let mut t = Target::new(target);
    {
        let mut c = Canvas::new(&mut t, full, &uikit::DARK);
        c.fill(full, bg);
        draw_str(&mut c, &BOLD, 10, 8, title, uikit::color::WHITE, bg);
        let y = 8 + BOLD.line_height() + 6;
        let m = draw_para(
            &mut c,
            10,
            y,
            full.w - 20,
            &Para {
                max_lines: 9,
                ..Para::plain(text, &MONO)
            },
            &Colors::on(&uikit::DARK, Color::hex(0xFFE0E0), bg),
        );
        let _ = m;
        draw_str(
            &mut c,
            &SMALL,
            10,
            full.h - SMALL.line_height() - 6,
            "Restarting\u{2026}",
            Color::hex(0xFFB0B0),
            bg,
        );
    }
    let _ = t.finish();
}
