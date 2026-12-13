//! Analog clock screensaver with the date. Adapts to any screen size, to black/white panels
//! and to slow (e-paper) displays, where it redraws once a minute and drops the second hand.
//@ mem=16k stack=4k
#![no_std]
#![no_main]
use m5app::prelude::*;

fn hand(cx: i32, cy: i32, deg: i32, len: i32, width: i32, color: Color) {
    let x = cx + len * math::isin(deg) / 1024;
    let y = cy - len * math::icos(deg) / 1024;
    gfx::thick_line(cx, cy, x, y, width, color);
}

fn main() {
    let caps = sys::caps();
    let (bg, fg, dim, accent) = if caps.mono {
        (WHITE, BLACK, BLACK, BLACK)
    } else {
        (BLACK, WHITE, GRAY, ORANGE)
    };
    loop {
        let (w, h) = gfx::size();
        let font = if w >= 300 { Font::Large } else { Font::Medium };
        let text_h = gfx::font_height(font) + 6;
        let r = (w.min(h - text_h) / 2 - 4).max(10);
        let (cx, cy) = (w / 2, (h - text_h) / 2);

        // Uptime stands in until the clock is set.
        let up = (time::now_ms() / 1000) as u32;
        let t = time::local();
        let (hh, mm, ss) = match &t {
            Some(t) => (t.hour, t.minute, t.second),
            None => (up / 3600 % 24, up / 60 % 60, up % 60),
        };

        gfx::clear(bg);
        gfx::circle(cx, cy, r, dim);
        for i in 0..12 {
            let (s, c) = (math::isin(i * 30), math::icos(i * 30));
            let inner = if i % 3 == 0 { r - r / 6 } else { r - r / 12 };
            gfx::line(
                cx + inner * s / 1024,
                cy - inner * c / 1024,
                cx + (r - 1) * s / 1024,
                cy - (r - 1) * c / 1024,
                fg,
            );
        }
        hand(cx, cy, (hh as i32 % 12) * 30 + mm as i32 / 2, r * 55 / 100, 5, fg);
        hand(cx, cy, mm as i32 * 6 + ss as i32 / 10, r * 82 / 100, 3, fg);
        if !caps.slow {
            hand(cx, cy, ss as i32 * 6, r * 90 / 100, 1, accent);
        }
        gfx::fill_circle(cx, cy, 4, accent);

        let line = match &t {
            Some(t) => sfmt!(40, "{} {} {} {}", t.weekday_name(), t.day, t.month_name(), t.year),
            None => sfmt!(40, "{:02}:{:02} (clock not set)", hh, mm),
        };
        gfx::text_centered(w / 2, h - text_h + 3, &line, font, fg);
        gfx::frame();

        // Sleep until the picture changes: the next second, or the next minute on e-paper.
        let ms = if caps.slow {
            (60 - ss) * 1000
        } else {
            1000 - (time::now_ms() % 1000) as u32
        };
        time::sleep_ms(ms);
    }
}
m5app::app!(main, name = "clock", fullscreen = true);
