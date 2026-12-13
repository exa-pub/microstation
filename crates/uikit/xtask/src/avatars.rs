//! Bot avatars: the official app's artwork, rasterised from the SVG
//! outlines (`assets/avatars/<shape>.svg`, see
//! `assets/avatars/README.md`): a posed body outline
//! with two eye holes. Output: 4-bpp masks (tinted at draw time).

use std::f32::consts::PI;
use std::fs;
use std::path::Path;

/// Shape ids in atlas order (must match `AvatarShape` in `src/avatar.rs`).
pub const SHAPES: &[&str] = &[
    "blob", "pebble", "bean", "egg", "squircle", "tablet", "capsule", "cylinder", "hex", "gem",
    "crystal", "wedge", "shield", "dome", "arch", "cloud", "teardrop", "leaf", "square", "sparkle",
    "clover", "flower", "heart", "house", "star", "pumpkin",
];

/// Sides of the avatar masks in pixels. Each size is rasterised on its own
/// (no run-time scaling), with the eye holes widened a little at the small
/// sizes so that they survive there — on 1-bit screens too.
pub const AVATAR_SIZES: [usize; 4] = [64, 32, 24, 16];

/// How far (view-box units) the eye holes are grown at a given size.
fn eye_grow(px: usize) -> f32 {
    match px {
        0..=16 => 2.6,
        17..=24 => 2.0,
        25..=32 => 1.0,
        _ => 0.0,
    }
}

/// View-box units shown across the cell for ordinary shapes: the app draws
/// the 192-unit view box 55.19 px wide around a 36 px avatar box, i.e. the
/// box spans 125 units. Shapes that are larger than this are scaled down to
/// fit the cell.
const WINDOW: f32 = 126.0;

type Pt = (f32, f32);
type Poly = Vec<Pt>;

/// Flatten an SVG path made of absolute `M`, `L`, `A` and `Z` commands into
/// closed polygons.
fn parse_path(d: &str) -> Vec<Poly> {
    let mut polys: Vec<Poly> = Vec::new();
    let mut cur: Poly = Vec::new();
    let mut cmd = 'M';
    let mut nums: Vec<f32> = Vec::new();
    let flush = |cmd: char, nums: &mut Vec<f32>, cur: &mut Poly, polys: &mut Vec<Poly>| {
        match cmd {
            'M' => {
                if nums.len() >= 2 {
                    if cur.len() > 2 {
                        polys.push(std::mem::take(cur));
                    } else {
                        cur.clear();
                    }
                    for p in nums.as_chunks::<2>().0 {
                        cur.push((p[0], p[1]));
                    }
                }
            }
            'L' => {
                for p in nums.as_chunks::<2>().0 {
                    cur.push((p[0], p[1]));
                }
            }
            'A' => {
                for a in nums.as_chunks::<7>().0 {
                    let from = *cur.last().expect("arc without a start point");
                    arc(
                        cur,
                        from,
                        a[0],
                        a[1],
                        a[2],
                        a[3] != 0.0,
                        a[4] != 0.0,
                        (a[5], a[6]),
                    );
                }
            }
            'Z' => {
                if cur.len() > 2 {
                    polys.push(std::mem::take(cur));
                }
            }
            other => panic!("unsupported path command {other}"),
        }
        nums.clear();
    };
    let mut tok = String::new();
    let push_tok = |tok: &mut String, nums: &mut Vec<f32>| {
        if !tok.is_empty() {
            nums.push(tok.parse().expect("number in path"));
            tok.clear();
        }
    };
    for ch in d.chars() {
        match ch {
            'M' | 'L' | 'A' | 'Z' => {
                push_tok(&mut tok, &mut nums);
                flush(cmd, &mut nums, &mut cur, &mut polys);
                cmd = ch;
                if ch == 'Z' {
                    flush('Z', &mut nums, &mut cur, &mut polys);
                    cmd = 'L';
                }
            }
            '0'..='9' | '.' | 'e' => tok.push(ch),
            '-' => {
                if !tok.is_empty() && !tok.ends_with('e') {
                    push_tok(&mut tok, &mut nums);
                }
                tok.push(ch);
            }
            _ => push_tok(&mut tok, &mut nums),
        }
    }
    push_tok(&mut tok, &mut nums);
    flush(cmd, &mut nums, &mut cur, &mut polys);
    if cur.len() > 2 {
        polys.push(cur);
    }
    polys
}

/// SVG elliptical arc (endpoint parameterisation) as line segments.
#[allow(clippy::too_many_arguments)]
fn arc(out: &mut Poly, from: Pt, rx: f32, ry: f32, rot_deg: f32, large: bool, sweep: bool, to: Pt) {
    let (mut rx, mut ry) = (rx.abs(), ry.abs());
    if rx < 1e-6 || ry < 1e-6 {
        out.push(to);
        return;
    }
    let phi = rot_deg.to_radians();
    let (c, s) = (phi.cos(), phi.sin());
    let (dx, dy) = ((from.0 - to.0) / 2.0, (from.1 - to.1) / 2.0);
    let (x1, y1) = (c * dx + s * dy, -s * dx + c * dy);
    let lambda = x1 * x1 / (rx * rx) + y1 * y1 / (ry * ry);
    if lambda > 1.0 {
        rx *= lambda.sqrt();
        ry *= lambda.sqrt();
    }
    let num = (rx * rx * ry * ry - rx * rx * y1 * y1 - ry * ry * x1 * x1).max(0.0);
    let den = rx * rx * y1 * y1 + ry * ry * x1 * x1;
    let mut k = if den > 0.0 { (num / den).sqrt() } else { 0.0 };
    if large == sweep {
        k = -k;
    }
    let (cxp, cyp) = (k * rx * y1 / ry, -k * ry * x1 / rx);
    let (cx, cy) = (
        c * cxp - s * cyp + (from.0 + to.0) / 2.0,
        s * cxp + c * cyp + (from.1 + to.1) / 2.0,
    );
    let ang = |ux: f32, uy: f32| uy.atan2(ux);
    let a0 = ang((x1 - cxp) / rx, (y1 - cyp) / ry);
    let mut da = ang((-x1 - cxp) / rx, (-y1 - cyp) / ry) - a0;
    if sweep && da < 0.0 {
        da += 2.0 * PI;
    } else if !sweep && da > 0.0 {
        da -= 2.0 * PI;
    }
    let steps = ((da.abs() / (PI / 24.0)).ceil() as usize).max(2);
    for i in 1..=steps {
        let a = a0 + da * i as f32 / steps as f32;
        let (px, py) = (rx * a.cos(), ry * a.sin());
        out.push((c * px - s * py + cx, s * px + c * py + cy));
    }
}

/// Non-zero winding test.
fn winding(p: &Poly, x: f32, y: f32) -> i32 {
    let mut w = 0;
    let mut j = p.len() - 1;
    for i in 0..p.len() {
        let (a, b) = (p[j], p[i]);
        let side = (b.0 - a.0) * (y - a.1) - (x - a.0) * (b.1 - a.1);
        if a.1 <= y {
            if b.1 > y && side > 0.0 {
                w += 1;
            }
        } else if b.1 <= y && side < 0.0 {
            w -= 1;
        }
        j = i;
    }
    w
}

/// One character in view-box coordinates.
pub struct Character {
    /// Ink: union of these polygons…
    body: Vec<Poly>,
    /// …minus these (the eyes).
    holes: Vec<Poly>,
}

/// Squared distance from a point to a polygon's outline.
fn dist2(p: &Poly, x: f32, y: f32) -> f32 {
    let mut best = f32::MAX;
    let mut j = p.len() - 1;
    for i in 0..p.len() {
        let (a, b) = (p[j], p[i]);
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len2 = dx * dx + dy * dy;
        let t = if len2 > 0.0 {
            (((x - a.0) * dx + (y - a.1) * dy) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let (qx, qy) = (a.0 + t * dx - x, a.1 + t * dy - y);
        best = best.min(qx * qx + qy * qy);
        j = i;
    }
    best
}

impl Character {
    /// Load `assets/avatars/<shape>.svg`.
    pub fn load(dir: &Path, shape: &str) -> Character {
        let svg = fs::read_to_string(dir.join(format!("{shape}.svg")))
            .unwrap_or_else(|e| panic!("{shape}.svg: {e}"));
        let paths = |s: &str| -> Vec<Poly> {
            let mut out = Vec::new();
            let mut rest = s;
            while let Some(i) = rest.find(" d=\"") {
                let tail = &rest[i + 4..];
                let end = tail.find('"').expect("unterminated path");
                out.extend(parse_path(&tail[..end]));
                rest = &tail[end..];
            }
            out
        };
        let shift = |polys: Vec<Poly>, by: f32| -> Vec<Poly> {
            polys
                .into_iter()
                .map(|p| p.into_iter().map(|(x, y)| (x + by, y + by)).collect())
                .collect()
        };
        match (
            svg.find("<defs>"),
            svg.find("<mask"),
            svg.find("</mask>"),
            svg.find("</defs>"),
        ) {
            (Some(d0), Some(m0), Some(m1), Some(d1)) => {
                // Body and holes live in a 160 box moved by (16, 16); parts
                // painted after the body (the pumpkin's stem) are plain ink here.
                let mut body = shift(paths(&svg[d0..m0]), 16.0);
                body.extend(shift(paths(&svg[d1..]), 16.0));
                Character {
                    body,
                    holes: shift(paths(&svg[m0..m1]), 16.0),
                }
            }
            _ => {
                // One even-odd path: the first sub-path is the body, the
                // others are the eyes.
                let mut all = paths(&svg);
                let holes = all.split_off(1);
                Character { body: all, holes }
            }
        }
    }

    fn inside(&self, x: f32, y: f32, grow: f32) -> bool {
        self.body.iter().any(|p| winding(p, x, y) != 0)
            && !self
                .holes
                .iter()
                .any(|p| winding(p, x, y) != 0 || (grow > 0.0 && dist2(p, x, y) <= grow * grow))
    }

    /// Bounding box of the ink.
    fn bounds(&self) -> (f32, f32, f32, f32) {
        let mut b = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in &self.body {
            for &(x, y) in p {
                b = (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y));
            }
        }
        b
    }

    /// Rasterise into a `px`×`px` cell of 4-bit coverage, centred on the
    /// ink, `window` view-box units across (less if the ink is larger).
    pub fn raster(&self, px: usize, window: f32, margin_px: f32, grow: f32) -> Vec<u8> {
        const SS: usize = 6;
        let (x0, y0, x1, y1) = self.bounds();
        let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        let need = (x1 - x0).max(y1 - y0) * px as f32 / (px as f32 - 2.0 * margin_px);
        let span = window.max(need);
        let origin = (cx - span / 2.0, cy - span / 2.0);
        let mut out = vec![0u8; px * px];
        for j in 0..px {
            for i in 0..px {
                let mut hit = 0;
                for sy in 0..SS {
                    for sx in 0..SS {
                        let x = origin.0
                            + (i as f32 + (sx as f32 + 0.5) / SS as f32) / px as f32 * span;
                        let y = origin.1
                            + (j as f32 + (sy as f32 + 0.5) / SS as f32) / px as f32 * span;
                        if self.inside(x, y, grow) {
                            hit += 1;
                        }
                    }
                }
                out[j * px + i] = ((hit * 15 + SS * SS / 2) / (SS * SS)) as u8;
            }
        }
        out
    }
}

/// One avatar body with its eye holes at one of [`AVATAR_SIZES`].
pub fn avatar_cell(dir: &Path, shape: &str, px: usize) -> Vec<u8> {
    Character::load(dir, shape).raster(px, WINDOW, if px >= 32 { 1.0 } else { 0.5 }, eye_grow(px))
}

/// The generic bot mark for the icon atlas: the service's default
/// character, the posed blob.
pub fn mark_cell(dir: &Path, px: usize) -> Vec<u8> {
    // Icons fill their cell a little less than avatars do.
    Character::load(dir, "blob").raster(px, 0.0, px as f32 / 12.0, eye_grow(px) * 1.2)
}
