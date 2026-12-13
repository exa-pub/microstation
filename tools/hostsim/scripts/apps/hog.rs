//! Takes the whole screen, computes as much as it is allowed to, paints a new colour with
//! every frame, ignores every touch and key, and never ends.
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "hog", fullscreen = true);

fn main() {
    let mono = sys::caps().mono;
    let mut x: u32 = 1;
    let mut n = 0u32;
    loop {
        for _ in 0..20000 {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            core::hint::black_box(x);
        }
        n += 1;
        let color = if mono {
            if n % 2 == 0 { WHITE } else { BLACK }
        } else {
            rgb((x >> 8) as u8, (x >> 16) as u8, (x >> 24) as u8)
        };
        gfx::clear(color);
        gfx::frame();
    }
}
