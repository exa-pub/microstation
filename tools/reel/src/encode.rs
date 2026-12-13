//! PNG in and out, and the GIF: one global palette for all frames, each frame only the
//! rectangle that changed, its unchanged pixels transparent.

use crate::draw::{Img, Rgb};
use std::collections::HashMap;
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
        .map(|p| if n < 3 { [p[0]; 3] } else { [p[0], p[1], p[2]] })
        .collect();
    Ok(Img {
        w: info.width as usize,
        h: info.height as usize,
        px,
    })
}

/// Saves a picture, indexed when it has at most 256 colours. -> bytes written.
pub fn save_png(path: &Path, img: &Img) -> Result<usize, String> {
    let err = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let file = File::create(path).map_err(|e| err(&e))?;
    let mut enc = png::Encoder::new(BufWriter::new(file), img.w as u32, img.h as u32);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Best);
    let pal = palette(std::slice::from_ref(img), 256);
    let data = if pal.colors.len() <= 256 && pal.exact {
        enc.set_color(png::ColorType::Indexed);
        enc.set_palette(pal.colors.iter().flatten().copied().collect::<Vec<u8>>());
        img.px.iter().map(|p| pal.index[p]).collect()
    } else {
        enc.set_color(png::ColorType::Rgb);
        img.px.iter().flatten().copied().collect::<Vec<u8>>()
    };
    let mut w = enc.write_header().map_err(|e| err(&e))?;
    w.write_image_data(&data).map_err(|e| err(&e))?;
    w.finish().map_err(|e| err(&e))?;
    Ok(std::fs::metadata(path).map_err(|e| err(&e))?.len() as usize)
}

struct Palette {
    colors: Vec<Rgb>,
    index: HashMap<Rgb, u8>,
    /// Every colour has its own entry.
    exact: bool,
}

/// Up to `max` colours of all frames, picked by frequency in passes that first leave out
/// colours close to one already picked (so that rare but distinct colours get an entry);
/// every other colour maps to its nearest.
fn palette(frames: &[Img], max: usize) -> Palette {
    let mut count: HashMap<Rgb, u64> = HashMap::new();
    for f in frames {
        for &p in &f.px {
            *count.entry(p).or_default() += 1;
        }
    }
    let mut all: Vec<(Rgb, u64)> = count.into_iter().collect();
    all.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let exact = all.len() <= max;
    let dist = |a: Rgb, b: Rgb| {
        (0..3)
            .map(|i| (a[i] as i32 - b[i] as i32).pow(2))
            .sum::<i32>()
    };
    let mut colors: Vec<Rgb> = Vec::new();
    for gap in [400, 150, 50, 0] {
        for &(c, _) in &all {
            if colors.len() == max {
                break;
            }
            if colors.iter().all(|&p| dist(c, p) > gap) {
                colors.push(c);
            }
        }
    }
    let index = all
        .iter()
        .map(|&(c, _)| {
            let i = (0..colors.len())
                .min_by_key(|&i| dist(c, colors[i]))
                .unwrap_or(0);
            (c, i as u8)
        })
        .collect();
    Palette {
        colors,
        index,
        exact,
    }
}

/// Writes the frames, each shown for `delay` hundredths of a second. -> bytes written.
/// `dump`: also write each frame, as the GIF shows it, as a PNG there.
pub fn gif(path: &Path, frames: &[Img], delay: u16, dump: Option<&Path>) -> Result<usize, String> {
    let err = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let (w, h) = (frames[0].w, frames[0].h);
    // index 255 is kept for "unchanged"
    let pal = palette(frames, 255);
    if !pal.exact {
        eprintln!(
            "reel: {} colours, the rarest are replaced by their nearest of the 255 kept",
            pal.index.len()
        );
    }
    let mut colors: Vec<u8> = pal.colors.iter().flatten().copied().collect();
    colors.resize(256 * 3, 0);
    let file = File::create(path).map_err(|e| err(&e))?;
    let mut enc = gif::Encoder::new(BufWriter::new(file), w as u16, h as u16, &colors)
        .map_err(|e| err(&e))?;
    enc.set_repeat(gif::Repeat::Infinite).map_err(|e| err(&e))?;

    const CLEAR: u8 = 255;
    let indexed: Vec<Vec<u8>> = frames
        .iter()
        .map(|f| f.px.iter().map(|p| pal.index[p]).collect())
        .collect();
    if let Some(dir) = dump {
        std::fs::create_dir_all(dir).map_err(|e| err(&e))?;
        for (i, f) in indexed.iter().enumerate() {
            let img = Img {
                w,
                h,
                px: f.iter().map(|&k| pal.colors[k as usize]).collect(),
            };
            save_png(&dir.join(format!("{i:04}.png")), &img)?;
        }
    }
    // (frame, how many frame times it stays)
    let mut runs: Vec<(usize, u16)> = Vec::new();
    for i in 0..indexed.len() {
        match runs.last_mut() {
            Some(r) if indexed[r.0] == indexed[i] => r.1 += 1,
            _ => runs.push((i, 1)),
        }
    }
    let mut prev: Option<&Vec<u8>> = None;
    for &(i, n) in &runs {
        let cur = &indexed[i];
        let (x0, y0, x1, y1) = match prev {
            None => (0, 0, w, h),
            Some(p) => {
                let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
                for y in 0..h {
                    for x in 0..w {
                        if p[y * w + x] != cur[y * w + x] {
                            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
                        }
                    }
                }
                (x0, y0, x1, y1)
            }
        };
        let mut buf = Vec::with_capacity((x1 - x0) * (y1 - y0));
        for y in y0..y1 {
            for x in x0..x1 {
                let v = cur[y * w + x];
                buf.push(if prev.is_some_and(|p| p[y * w + x] == v) {
                    CLEAR
                } else {
                    v
                });
            }
        }
        let frame = gif::Frame {
            left: x0 as u16,
            top: y0 as u16,
            width: (x1 - x0) as u16,
            height: (y1 - y0) as u16,
            buffer: buf.into(),
            transparent: prev.map(|_| CLEAR),
            dispose: gif::DisposalMethod::Keep,
            delay: delay * n,
            ..gif::Frame::default()
        };
        enc.write_frame(&frame).map_err(|e| err(&e))?;
        prev = Some(cur);
    }
    drop(enc);
    Ok(std::fs::metadata(path).map_err(|e| err(&e))?.len() as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(c: Rgb, dot: Option<(usize, usize, Rgb)>) -> Img {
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
    fn the_gif_shows_every_frame_as_given() {
        let frames = vec![
            frame([10, 20, 30], None),
            frame([10, 20, 30], None),
            frame([10, 20, 30], Some((3, 2, [200, 0, 0]))),
            frame([10, 20, 30], Some((12, 6, [0, 200, 0]))),
        ];
        let dir = std::env::temp_dir().join(format!("reel-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.gif");
        gif(&path, &frames, 10, None).unwrap();

        let mut opts = gif::DecodeOptions::new();
        opts.set_color_output(gif::ColorOutput::RGBA);
        let mut dec = opts.read_info(File::open(&path).unwrap()).unwrap();
        let mut screen = vec![[0u8; 3]; 128];
        let mut shown = Vec::new();
        while let Some(f) = dec.read_next_frame().unwrap() {
            for y in 0..f.height as usize {
                for x in 0..f.width as usize {
                    let p = &f.buffer[(y * f.width as usize + x) * 4..][..4];
                    if p[3] != 0 {
                        screen[(f.top as usize + y) * 16 + f.left as usize + x] =
                            [p[0], p[1], p[2]];
                    }
                }
            }
            shown.push((screen.clone(), f.delay));
        }
        std::fs::remove_dir_all(&dir).unwrap();
        // the two equal frames are one, shown twice as long
        assert_eq!(shown.len(), 3);
        assert_eq!(shown[0], (frames[0].px.clone(), 20));
        assert_eq!(shown[1], (frames[2].px.clone(), 10));
        assert_eq!(shown[2], (frames[3].px.clone(), 10));
    }

    #[test]
    fn a_rare_distinct_colour_keeps_its_entry() {
        // 300 dark colours, each twice, and one pixel of red: red is kept
        let dark = (0..600).map(|i| [(i % 100) as u8, (i % 3) as u8 * 20, 50]);
        let img = Img {
            w: 601,
            h: 1,
            px: dark.chain([[255, 0, 0]]).collect(),
        };
        let pal = palette(std::slice::from_ref(&img), 16);
        assert!(!pal.exact);
        assert_eq!(pal.colors[pal.index[&[255, 0, 0]] as usize], [255, 0, 0]);
    }
}
