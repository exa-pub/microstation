//! Requests of the bench console to the panel (`colors`, `lcd XX [DATA..]`), served by the
//! Core2's display driver at its next flush.
#![cfg_attr(
    not(any(
        board_display = "dcs-spi",
        board_display = "dcs-qspi",
        board_display = "dcs-i80",
        board_display = "rgb"
    )),
    allow(dead_code)
)]
use core::sync::atomic::{AtomicBool, AtomicU8};

/// 0 = nothing, 1 = show the colour test, 2 = end it, 3 = send `CMD`
pub static REQ: AtomicU8 = AtomicU8::new(0);
/// While set the UI's flushes do not reach the panel (an RGB panel's stream has no flushes).
#[cfg_attr(board_display = "rgb", allow(dead_code))]
pub static HOLD: AtomicBool = AtomicBool::new(false);
pub static CMD_LEN: AtomicU8 = AtomicU8::new(0);
pub static CMD: [AtomicU8; 17] = [const { AtomicU8::new(0) }; 17];

/// Named colour bars, a grey staircase and black/white fields, with labels.
pub fn draw<D>(target: &mut D)
where
    D: embedded_graphics_core::draw_target::DrawTarget<
            Color = embedded_graphics_core::pixelcolor::Rgb565,
        >,
{
    use uikit::{
        Color, Rect,
        canvas::{Canvas, Target},
        font::{BOLD, SMALL},
        text::draw_str,
    };
    let size = target.bounding_box().size;
    let (w, h) = (size.width as i32, size.height as i32);
    let full = Rect::new(0, 0, w, h);
    let mut t = Target::new(target);
    {
        let mut c = Canvas::new(&mut t, full, &uikit::DARK);
        let black = Color::hex(0x000000);
        let white = Color::hex(0xFFFFFF);
        c.fill(full, black);
        draw_str(
            &mut c,
            &BOLD,
            6,
            2,
            "Colour test: bars as named?",
            white,
            black,
        );
        let top = 4 + BOLD.line_height();
        let bars: [(&str, u32); 8] = [
            ("RED", 0xFF0000),
            ("GREEN", 0x00FF00),
            ("BLUE", 0x0000FF),
            ("YELLOW", 0xFFFF00),
            ("CYAN", 0x00FFFF),
            ("MAGENTA", 0xFF00FF),
            ("WHITE", 0xFFFFFF),
            ("BLACK", 0x000000),
        ];
        let bw = w / 4;
        let low = (h / 4).min(60); // (the greys and their caption)
        let bh = (h - top - low) / 2;
        for (i, (name, rgb)) in bars.iter().enumerate() {
            let (col, row) = (i as i32 % 4, i as i32 / 4);
            let r = Rect::new(col * bw, top + row * bh, bw, bh);
            let bg = Color::hex(*rgb);
            c.fill(r, bg);
            // the outline keeps the black bar visible
            c.fill(Rect::new(r.x, r.y, r.w, 1), white);
            c.fill(Rect::new(r.x, r.y, 1, r.h), white);
            let fg = if matches!(*rgb, 0xFF0000 | 0x0000FF | 0x000000 | 0xFF00FF) {
                white
            } else {
                black
            };
            draw_str(&mut c, &SMALL, r.x + 6, r.y + bh / 2 - 6, name, fg, bg);
        }
        // grey staircase: 16 steps from black (left) to white (right)
        let gy = top + 2 * bh;
        for i in 0..16 {
            let v = (i * 255 / 15) as u32;
            c.fill(
                Rect::new(i * w / 16, gy, w / 16, low / 2),
                Color::hex(v << 16 | v << 8 | v),
            );
        }
        draw_str(
            &mut c,
            &SMALL,
            6,
            gy + low / 2 + 4,
            "16 grey steps, black left, white right",
            white,
            black,
        );
    }
    let _ = t.finish();
}
