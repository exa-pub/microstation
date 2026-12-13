//! reel: the README's demo of both boards. Reads the screens capture.py recorded, lays them
//! into the drawn enclosures scene by scene (story.txt), and writes the animated PNG and the
//! stills, both transparent around the devices.
//!
//!     cargo run --release -- CAPTURE_DIR OUT_DIR [--story FILE] [--frames DIR]
//!
//! `--frames DIR` also writes every frame of the animation as a PNG, to look at one by one.

mod devices;
mod draw;
mod encode;

use draw::{Img, Rgba, mix, opaque};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The recorded screens of one device: (seconds, picture), and the story's marks.
struct Track {
    frames: Vec<(f64, Img)>,
    marks: HashMap<String, f64>,
}

impl Track {
    fn load(dir: &Path) -> Result<Track, String> {
        let read = |name: &str| {
            std::fs::read_to_string(dir.join(name))
                .map_err(|e| format!("{}: {e}", dir.join(name).display()))
        };
        let mut frames = Vec::new();
        for line in read("frames.txt")?.lines() {
            let (t, file) = line
                .split_once(' ')
                .ok_or(format!("frames.txt: {line:?}"))?;
            frames.push((
                t.parse().map_err(|_| format!("frames.txt: {line:?}"))?,
                encode::load_png(&dir.join(file))?,
            ));
        }
        let mut marks = HashMap::new();
        for line in read("marks.txt")?.lines() {
            let (t, name) = line.split_once(' ').ok_or(format!("marks.txt: {line:?}"))?;
            marks.insert(
                name.to_string(),
                t.parse().map_err(|_| format!("marks.txt: {line:?}"))?,
            );
        }
        if frames.is_empty() {
            return Err(format!("{}: no frames", dir.display()));
        }
        Ok(Track { frames, marks })
    }

    /// The picture on the screen at `t`.
    fn at(&self, t: f64) -> &Img {
        let i = self.frames.partition_point(|f| f.0 <= t);
        &self.frames[i.saturating_sub(1)].1
    }

    /// `MARK[+SECONDS][*SPEED]` -> (start, speed).
    fn spec(&self, s: &str) -> Result<(f64, f64), String> {
        let (s, speed) = match s.split_once('*') {
            Some((a, b)) => (a, b.parse().map_err(|_| format!("bad speed in {s:?}"))?),
            None => (s, 1.0),
        };
        let (mark, off) = match s.split_once('+') {
            Some((a, b)) => (
                a,
                b.parse::<f64>()
                    .map_err(|_| format!("bad offset in {s:?}"))?,
            ),
            None => (s, 0.0),
        };
        let t = self.marks.get(mark).ok_or(format!("no mark {mark:?}"))?;
        Ok((t + off, speed))
    }
}

/// The e-paper panel as the eye sees it: a new screen arrives with a short flash (the full
/// refresh), a change within a screen with a frame of grey where it changes (the partial one);
/// either takes one frame.
struct Panel {
    shown: Option<Img>,
}

impl Panel {
    fn show(&mut self, next: &Img) -> Img {
        let paper = |p: Rgba| {
            let l = (p[0] as u32 * 30 + p[1] as u32 * 59 + p[2] as u32 * 11) as f32 / 25500.0;
            opaque(mix(devices::INK, devices::PAPER, l))
        };
        let grey = |t: f32| opaque(mix(devices::PAPER, devices::INK, t));
        let ink = opaque(devices::INK);
        let new = Img {
            w: next.w,
            h: next.h,
            px: next.px.iter().map(|&p| paper(p)).collect(),
        };
        let Some(old) = self.shown.replace(new.clone()) else {
            return new;
        };
        // rows that change: a new screen changes most of them, an update a few bands
        let rows = (0..new.h)
            .filter(|&y| old.px[y * new.w..(y + 1) * new.w] != new.px[y * new.w..(y + 1) * new.w])
            .count();
        if rows == 0 {
            return new;
        }
        let full = rows * 10 > new.h * 6;
        let px = old
            .px
            .iter()
            .zip(&new.px)
            .map(|(&a, &b)| match (full, a == b) {
                // the whole glass inverted, at low contrast
                (true, _) => grey(if b == ink { 0.12 } else { 0.55 }),
                (false, true) => a,
                // what is being drawn comes in grey, what is being erased fades
                (false, false) if b == ink => grey(0.55),
                (false, false) => grey(0.2),
            })
            .collect();
        Img {
            w: new.w,
            h: new.h,
            px,
        }
    }
}

struct Story {
    size: (usize, usize),
    fps: f64,
    /// (seconds, Core2 spec, e-paper spec)
    scenes: Vec<(f64, String, String)>,
    /// (file, device, spec)
    stills: Vec<(String, String, String)>,
}

fn story(path: &Path) -> Result<Story, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut s = Story {
        size: (800, 470),
        fps: 10.0,
        scenes: Vec::new(),
        stills: Vec::new(),
    };
    for (n, line) in text.lines().enumerate() {
        let w: Vec<&str> = line
            .split('#')
            .next()
            .unwrap_or("")
            .split_whitespace()
            .collect();
        let bad = || format!("{}:{}: {line:?}", path.display(), n + 1);
        let num = |i: usize| w.get(i).and_then(|v| v.parse::<f64>().ok()).ok_or_else(bad);
        match w.first() {
            None => {}
            Some(&"size") => s.size = (num(1)? as usize, num(2)? as usize),
            Some(&"fps") => s.fps = num(1)?,
            Some(&"scene") if w.len() == 4 => s.scenes.push((num(1)?, w[2].into(), w[3].into())),
            Some(&"still") if w.len() == 4 => {
                s.stills.push((w[1].into(), w[2].into(), w[3].into()))
            }
            _ => return Err(bad()),
        }
    }
    Ok(s)
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut pos = Vec::new();
    let mut story_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("story.txt");
    let mut frames_dir = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--story" => story_path = it.next().ok_or("--story FILE")?.into(),
            "--frames" => frames_dir = Some(PathBuf::from(it.next().ok_or("--frames DIR")?)),
            _ => pos.push(PathBuf::from(a)),
        }
    }
    let [cap, out] = &pos[..] else {
        return Err("usage: reel CAPTURE_DIR OUT_DIR [--story FILE] [--frames DIR]".into());
    };
    let story = story(&story_path)?;
    let core2 = Track::load(&cap.join("core2-v13"))?;
    let paper = Track::load(&cap.join("epaper-1in54-v2"))?;
    let lay = devices::layout(story.size.0, story.size.1);
    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;

    let compose = |lay: &devices::Layout, c2: &Img, ep: &Img| {
        let mut img = lay.canvas.clone();
        img.blit(c2, lay.core2.0, lay.core2.1);
        img.blit(ep, lay.epaper.0, lay.epaper.1);
        img
    };
    let mut frames = Vec::new();
    let mut panel = Panel { shown: None };
    for (secs, a, b) in &story.scenes {
        let (ta, sa) = core2.spec(a)?;
        let (tb, sb) = paper.spec(b)?;
        let n = (secs * story.fps).round() as usize;
        for k in 0..n {
            let t = k as f64 / story.fps;
            let ep = panel.show(paper.at(tb + t * sb));
            frames.push(compose(&lay, core2.at(ta + t * sa), &ep));
        }
    }
    if let Some(dir) = &frames_dir {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        for (i, f) in frames.iter().enumerate() {
            encode::save_png(&dir.join(format!("{i:04}.png")), f)?;
        }
    }
    let demo = out.join("demo.png");
    let bytes = encode::apng(&demo, &frames, (100.0 / story.fps).round() as u16)?;
    println!(
        "{}: {} frames, {} bytes",
        demo.display(),
        frames.len(),
        bytes
    );

    // (the stills have room above and below the devices)
    let lay = devices::layout(story.size.0, story.size.1 + 48);
    for (file, device, spec) in &story.stills {
        let (c2, ep, bx) = match device.as_str() {
            "core2-v13" => (
                core2.at(core2.spec(spec)?.0),
                paper.frames[0].1.clone(),
                lay.core2_box,
            ),
            "epaper-1in54-v2" => (
                &core2.frames[0].1,
                paper.at(paper.spec(spec)?.0).clone(),
                lay.epaper_box,
            ),
            other => return Err(format!("still: unknown device {other:?}")),
        };
        let ep = Panel { shown: None }.show(&ep);
        let img = compose(&lay, c2, &ep).crop(bx.0, bx.1, bx.2, bx.3);
        let path = out.join(file);
        let bytes = encode::save_png(&path, &img)?;
        println!("{}: {}x{}, {} bytes", path.display(), img.w, img.h, bytes);
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("reel: {e}");
        std::process::exit(1);
    }
}
