//! Plasma animation. The picture is computed at 1/4 resolution into a small buffer and enlarged
//! by the host (`blit` with scale 4): per-pixel work at full resolution would be too slow.
//@ mem=64k
#![no_std]
#![no_main]
use m5app::prelude::*;

const SCALE: i32 = 4;

fn main() {
    let (w, h) = gfx::size();
    let (bw, bh) = ((w + SCALE - 1) / SCALE, (h + SCALE - 1) / SCALE);
    let mut buf: Vec<Color> = vec![0; (bw * bh) as usize];

    // 256-entry rainbow palette.
    let mut palette = [0 as Color; 256];
    for (i, p) in palette.iter_mut().enumerate() {
        let a = i as i32 * 360 / 256;
        let ch = |shift: i32| ((math::isin(a + shift) + 1024) * 255 / 2048) as u8;
        *p = rgb(ch(0), ch(120), ch(240));
    }

    let mut xs: Vec<i32> = vec![0; bw as usize];
    let mut ys: Vec<i32> = vec![0; bh as usize];
    let mut t = 0i32;
    loop {
        // Separable sine terms: three table lookups per pixel instead of three sine calls.
        for (x, v) in xs.iter_mut().enumerate() {
            *v = math::isin(x as i32 * 9 + t * 3) + math::isin(x as i32 * 4 - t * 2);
        }
        for (y, v) in ys.iter_mut().enumerate() {
            *v = math::isin(y as i32 * 11 - t * 4) + math::isin(y as i32 * 5 + t);
        }
        let mut i = 0;
        for y in 0..bh as usize {
            let row = ys[y] + t * 8;
            for x in 0..bw as usize {
                buf[i] = palette[(((xs[x] + row) >> 4) & 255) as usize];
                i += 1;
            }
        }
        gfx::blit(0, 0, bw, bh, &buf, None, SCALE);
        t += gfx::frame().clamp(1, 100) as i32 / 16 + 1;
    }
}
m5app::app!(main, name = "plasma", fullscreen = true);
