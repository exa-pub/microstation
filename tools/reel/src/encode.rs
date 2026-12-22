//! PNG in and out, and the animated PNG (APNG): RGBA, each frame only the rectangle that
//! changed, and in it (several devices change at once, far apart) the pixels that did.

use crate::draw::{CLEAR, Img, Rgba};
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

pub fn load_png(path: &Path) -> Result<Img, String> {
    let err = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let mut dec = png::Decoder::new(File::open(path).map_err(|e| err(&e))?);
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut r = dec.read_info().map_err(|e| err(&e))?;
    let mut buf = vec![0; r.output_buffer_size()];
    let info = r.next_frame(&mut buf).map_err(|e| err(&e))?;
    let n = info.color_type.samples();
    let px = buf[..info.buffer_size()]
        .chunks(n)
        .map(|p| match n {
            1 => [p[0], p[0], p[0], 255],
            2 => [p[0], p[0], p[0], p[1]],
            3 => [p[0], p[1], p[2], 255],
            _ => [p[0], p[1], p[2], p[3]],
        })
        .collect();
    Ok(Img {
        w: info.width as usize,
        h: info.height as usize,
        px,
    })
}

/// Saves a picture. -> bytes written.
pub fn save_png(path: &Path, img: &Img) -> Result<usize, String> {
    apng(path, std::slice::from_ref(img), 0)
}

/// Writes the frames as RGBA, each shown for `delay` hundredths of a second; more than one
/// make an endless APNG. -> bytes written.
pub fn apng(path: &Path, frames: &[Img], delay: u16) -> Result<usize, String> {
    let err = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let (w, h) = (frames[0].w, frames[0].h);
    // (frame, how many frame times it stays)
    let mut runs: Vec<(usize, u16)> = Vec::new();
    for i in 0..frames.len() {
        match runs.last_mut() {
            Some(r) if frames[r.0].px == frames[i].px => r.1 += 1,
            _ => runs.push((i, 1)),
        }
    }
    let mut file = BufWriter::new(File::create(path).map_err(|e| err(&e))?);
    let mut enc = png::Encoder::new(&mut file, w as u32, h as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Best);
    enc.set_adaptive_filter(png::AdaptiveFilterType::Adaptive);
    if runs.len() > 1 {
        enc.set_animated(runs.len() as u32, 0)
            .map_err(|e| err(&e))?;
    }
    let mut out = enc.write_header().map_err(|e| err(&e))?;
    let mut prev: Option<&Img> = None;
    for &(i, n) in &runs {
        let cur = &frames[i];
        let (x0, y0, x1, y1) = match prev {
            None => (0, 0, w, h),
            Some(p) => {
                let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
                for y in 0..h {
                    for x in 0..w {
                        if p.px[y * w + x] != cur.px[y * w + x] {
                            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
                        }
                    }
                }
                (x0, y0, x1, y1)
            }
        };
        let mut px = Vec::with_capacity((x1 - x0) * (y1 - y0));
        for y in y0..y1 {
            px.extend((y * w + x0..y * w + x1).map(|i| (cur.px[i], prev.map(|p| p.px[i]))));
        }
        // laid over the last frame, what did not change is clear and packs to nothing; only a
        // change to a pixel that is not opaque needs the rectangle as it is
        let over = prev.is_some() && px.iter().all(|&(c, p)| Some(c) == p || c[3] == 255);
        let shown = |&(c, p): &(Rgba, Option<Rgba>)| if over && Some(c) == p { CLEAR } else { c };
        let buf: Vec<u8> = px.iter().flat_map(shown).collect();
        if runs.len() > 1 {
            // (the position first goes to 0, 0 so that any size of rectangle fits)
            out.reset_frame_position().map_err(|e| err(&e))?;
            out.set_frame_dimension((x1 - x0) as u32, (y1 - y0) as u32)
                .map_err(|e| err(&e))?;
            out.set_frame_position(x0 as u32, y0 as u32)
                .map_err(|e| err(&e))?;
            out.set_frame_delay(delay * n, 100).map_err(|e| err(&e))?;
            out.set_blend_op(if over {
                png::BlendOp::Over
            } else {
                png::BlendOp::Source
            })
            .map_err(|e| err(&e))?;
            out.set_dispose_op(png::DisposeOp::None)
                .map_err(|e| err(&e))?;
        }
        out.write_image_data(&buf).map_err(|e| err(&e))?;
        prev = Some(cur);
    }
    out.finish().map_err(|e| err(&e))?;
    drop(file);
    Ok(std::fs::metadata(path).map_err(|e| err(&e))?.len() as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(c: Rgba, dot: Option<(usize, usize, Rgba)>) -> Img {
        let mut img = Img {
            w: 16,
            h: 8,
            px: vec![c; 128],
        };
        if let Some((x, y, d)) = dot {
            img.px[y * 16 + x] = d;
        }
        img
    }

    #[test]
    fn the_apng_shows_every_frame_as_given() {
        // a half transparent background, and changes that are opaque or clear
        let bg = [10, 20, 30, 128];
        let frames = vec![
            frame(bg, None),
            frame(bg, None),
            Img {
                px: [
                    &frame(bg, Some((3, 2, [200, 0, 0, 255]))).px[..64],
                    &[[0, 0, 9, 255]; 64][..],
                ]
                .concat(),
                ..frame(bg, None)
            },
            frame(bg, Some((12, 6, [0, 0, 0, 0]))),
        ];
        let dir = std::env::temp_dir().join(format!("reel-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.png");
        apng(&path, &frames, 10).unwrap();

        let mut dec = png::Decoder::new(File::open(&path).unwrap());
        dec.set_transformations(png::Transformations::EXPAND);
        let mut r = dec.read_info().unwrap();
        let mut buf = vec![0; r.output_buffer_size()];
        let mut screen = vec![[0u8; 4]; 128];
        let mut shown = Vec::new();
        for _ in 0..r.info().animation_control.unwrap().num_frames {
            r.next_frame(&mut buf).unwrap();
            let f = *r.info().frame_control.as_ref().unwrap();
            for y in 0..f.height as usize {
                for x in 0..f.width as usize {
                    let p = &buf[(y * f.width as usize + x) * 4..][..4];
                    if f.blend_op == png::BlendOp::Source || p[3] == 255 {
                        screen[(f.y_offset as usize + y) * 16 + f.x_offset as usize + x] =
                            [p[0], p[1], p[2], p[3]];
                    } else {
                        assert_eq!(p[3], 0);
                    }
                }
            }
            shown.push((screen.clone(), f.delay_num));
        }
        std::fs::remove_dir_all(&dir).unwrap();
        // the two equal frames are one, shown twice as long
        assert_eq!(shown.len(), 3);
        assert_eq!(shown[0], (frames[0].px.clone(), 20));
        assert_eq!(shown[1], (frames[2].px.clone(), 10));
        assert_eq!(shown[2], (frames[3].px.clone(), 10));
    }
}
