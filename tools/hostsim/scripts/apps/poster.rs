//! A home screen that never changes: a frame, a sun, a line of text. Fullscreen (where the
//! board gives it a low strip instead, the e-paper board's, only the frame and the text).
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "poster", fullscreen = true);

fn main() {
    let caps = sys::caps();
    let (bg, fg, sun) = if caps.mono {
        (WHITE, BLACK, BLACK)
    } else {
        (rgb(16, 0, 48), WHITE, ORANGE)
    };
    let (w, h) = gfx::size();
    gfx::clear(bg);
    gfx::rect(4, 4, w - 8, h - 8, fg);
    if h >= 100 {
        gfx::fill_circle(w / 2, h / 3, h / 6, sun);
        gfx::text_centered(w / 2, h * 2 / 3, "Home, sweet home", Font::Medium, fg);
    } else {
        gfx::text_centered(w / 2, (h - 18) / 2, "Home, sweet home", Font::Medium, fg);
    }
    gfx::frame();
    loop {
        input::wait(-1);
    }
}
