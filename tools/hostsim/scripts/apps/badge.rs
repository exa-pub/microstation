//! A badge in a window: greets, and counts the taps and key presses it gets. Lays itself out
//! from the screen size and draws black on white on a mono panel.
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "badge");

fn main() {
    let caps = sys::caps();
    let (bg, fg, hi) = if caps.mono {
        (WHITE, BLACK, BLACK)
    } else {
        (rgb(0, 40, 80), WHITE, YELLOW)
    };
    let mut presses = 0u32;
    loop {
        let (w, h) = gfx::size();
        gfx::clear(bg);
        gfx::fill_rect(0, 0, w, 6, hi);
        gfx::text_centered(w / 2, h / 4, "Hello from the bot", Font::Medium, fg);
        gfx::text_centered(w / 2, h / 2, &sfmt!(24, "presses: {}", presses), Font::Medium, hi);
        gfx::frame();
        match input::wait(-1) {
            Some(Event::TouchDown { .. }) | Some(Event::KeyDown(_)) => presses += 1,
            _ => {}
        }
    }
}
