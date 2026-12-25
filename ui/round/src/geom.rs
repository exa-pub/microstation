//! Drawing on a circle without floating point: sines from a table, anti-aliased rings and
//! arcs, radial bars.

use uikit::canvas::Canvas;
use uikit::{Color, Rect};

/// sin(0°..=90°) × 1024.
const SIN: [i16; 91] = [
    0, 18, 36, 54, 71, 89, 107, 125, 143, 160, 178, 195, 213, 230, 248, 265, 282, 299, 316, 333,
    350, 367, 384, 400, 416, 433, 449, 465, 481, 496, 512, 527, 543, 558, 573, 587, 602, 616, 630,
    644, 658, 672, 685, 698, 711, 724, 737, 749, 761, 773, 784, 796, 807, 818, 828, 839, 849, 859,
    868, 878, 887, 896, 904, 912, 920, 928, 935, 943, 949, 956, 962, 968, 974, 979, 984, 989, 994,
    998, 1002, 1005, 1008, 1011, 1014, 1016, 1018, 1020, 1022, 1023, 1023, 1024, 1024,
];

/// (sin, cos) × 1024 of `deg` degrees, 0° at the top, clockwise (screen coordinates: x right,
/// y down): the point at `deg` is (cx + r·sin, cy − r·cos).
pub fn sin_cos(deg: i32) -> (i32, i32) {
    let d = deg.rem_euclid(360);
    let s = |a: i32| -> i32 {
        match a {
            0..=90 => SIN[a as usize] as i32,
            91..=180 => SIN[(180 - a) as usize] as i32,
            181..=270 => -(SIN[(a - 180) as usize] as i32),
            _ => -(SIN[(360 - a) as usize] as i32),
        }
    };
    (s(d), s((d + 90) % 360))
}

/// The point at `deg` and radius `r` around (`cx`, `cy`).
pub fn at(cx: i32, cy: i32, r: i32, deg: i32) -> (i32, i32) {
    let (s, c) = sin_cos(deg);
    (
        cx + (r * s + 512).div_euclid(1024),
        cy - (r * c + 512).div_euclid(1024),
    )
}

/// Integer square root, rounded down. (In 32 bits: a circle's pixels ask for thousands a frame,
/// and the chips divide 64 bits in software.)
pub fn isqrt(v: u32) -> u32 {
    if v == 0 {
        return 0;
    }
    // Newton from above: from the power of two over the root
    let mut x = 1 << (32 - v.leading_zeros()).div_ceil(2);
    loop {
        let y = (x + v / x) / 2;
        if y >= x {
            return x;
        }
        x = y;
    }
}

/// Half the width of a circle of radius `r` at `dy` from its centre.
pub fn chord(r: i32, dy: i32) -> i32 {
    isqrt((r * r - dy * dy).max(0) as u32) as i32
}

/// The angle of a point seen from the centre, 0..360 (0° at the top, clockwise), to a degree.
fn angle(dx: i32, dy: i32) -> i32 {
    // the sine table backwards: the angle whose (sin, cos) points the same way
    let (x, y) = (dx, -dy);
    let len = isqrt((x * x + y * y) as u32).max(1) as i32;
    let s = x * 1024 / len;
    let c = y * 1024 / len;
    let a = SIN.partition_point(|&v| (v as i32) < s.abs()) as i32;
    match (s >= 0, c >= 0) {
        (true, true) => a,
        (true, false) => 180 - a,
        (false, false) => 180 + a,
        (false, true) => (360 - a) % 360,
    }
}

/// A ring (or an arc of it: from `from` degrees, `sweep` degrees clockwise) of outer radius
/// `r` and `width` around (`cx`, `cy`), anti-aliased on its round edges, on `bg`.
#[allow(clippy::too_many_arguments)]
pub fn arc(
    c: &mut Canvas<'_>,
    cx: i32,
    cy: i32,
    r: i32,
    width: i32,
    from: i32,
    sweep: i32,
    col: Color,
    bg: Color,
) {
    let b = Rect::new(cx - r - 1, cy - r - 1, 2 * r + 3, 2 * r + 3);
    let clip = c.clip().intersect(&b);
    if clip.is_empty() || sweep <= 0 {
        return;
    }
    let full = sweep >= 360;
    let from = from.rem_euclid(360);
    // in 1/16 px: the outer and inner edges
    let (ro, ri) = (r * 16, (r - width) * 16);
    // the squares of the distances that touch the ring: a root for its pixels only
    let touching = (ri - 7).max(0).pow(2)..(ro + 8).pow(2);
    for y in clip.y..clip.bottom() {
        let dy = y - cy;
        // the row's span inside the outer circle
        let half = chord(r + 1, dy);
        let (x0, x1) = ((cx - half).max(clip.x), (cx + half + 1).min(clip.right()));
        // ... and, passed over at once, its middle inside the ring (a pixel less on each side)
        let inside = touching.start - (dy * 16 + 8).pow(2);
        let hole = isqrt(inside.max(0) as u32) as i32 / 16 - 1;
        let mut run: Option<(i32, Color)> = None;
        let mut x = x0;
        while x < x1 {
            let dx = x - cx;
            // the distance of the pixel's centre, in 1/16 px
            let (fx, fy) = (dx * 16 + 8, dy * 16 + 8);
            let d2 = fx * fx + fy * fy;
            let mut cov = 0;
            if touching.contains(&d2) {
                let d = isqrt(d2 as u32) as i32;
                let cov_out = (ro + 8 - d).clamp(0, 16);
                let cov_in = (d - ri + 8).clamp(0, 16);
                cov = cov_out.min(cov_in);
            }
            if cov > 0 && !full {
                let a = (angle(dx, dy) - from).rem_euclid(360);
                if a >= sweep {
                    cov = 0;
                }
            }
            let px = if cov <= 0 {
                None
            } else {
                Some(bg.mix(col, (cov * 2) as u32))
            };
            match (run, px) {
                (Some((_, rc)), Some(p)) if p == rc => {}
                (Some((sx, rc)), _) => {
                    c.fill(Rect::new(sx, y, x - sx, 1), rc);
                    run = px.map(|p| (x, p));
                }
                (None, Some(p)) => run = Some((x, p)),
                (None, None) => {}
            }
            // (a pixel of the middle has just ended the run)
            x = if (-hole..hole).contains(&dx) {
                cx + hole
            } else {
                x + 1
            };
        }
        if let Some((sx, rc)) = run {
            c.fill(Rect::new(sx, y, x1 - sx, 1), rc);
        }
    }
}

/// A bar along the radius at `deg`: from `r0` out to `r1`, `w` wide, with round ends.
#[allow(clippy::too_many_arguments)]
pub fn ray(
    c: &mut Canvas<'_>,
    cx: i32,
    cy: i32,
    deg: i32,
    r0: i32,
    r1: i32,
    w: i32,
    col: Color,
    bg: Color,
) {
    let step = (w / 2).max(1);
    let mut t = r0;
    while t <= r1.max(r0) {
        let (x, y) = at(cx, cy, t, deg);
        c.disc(x - w / 2, y - w / 2, w, col, bg);
        t += step;
    }
}

/// The recent levels as bars around a circle of radius `r0`: each at most `len` long, the
/// newest at the top, older ones clockwise. Quiet ones are dots.
#[allow(clippy::too_many_arguments)]
pub fn radial_meter(
    c: &mut Canvas<'_>,
    cx: i32,
    cy: i32,
    r0: i32,
    len: i32,
    levels: &[u8],
    w: i32,
    col: Color,
    bg: Color,
) {
    let n = levels.len() as i32;
    if n == 0 {
        return;
    }
    for (i, &v) in levels.iter().rev().enumerate() {
        let deg = i as i32 * 360 / n;
        let l = (v as i32 * len / 100).max(0);
        let tint = if v < 4 { bg.mix(col, 12) } else { col };
        ray(c, cx, cy, deg, r0, r0 + l, w, tint, bg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every pixel of a frame, filled by [`arc`].
    struct Paint(alloc::vec::Vec<Color>, i32);
    impl uikit::canvas::Surface for Paint {
        fn fill(&mut self, r: Rect, c: Color) {
            for y in r.y..r.bottom() {
                for x in r.x..r.right() {
                    self.0[(y * self.1 + x) as usize] = c;
                }
            }
        }
        fn run(&mut self, _: i32, _: i32, _: &[Color]) {}
    }

    #[test]
    fn an_arc_colours_the_pixels_at_its_radius_wherever_the_clip_cuts_it() {
        let (n, th) = (130, &uikit::color::DARK);
        let (col, bg, none) = (Color(0xFFFF), Color(0), Color(0x1234));
        for (r, width, sweep) in [
            (60, 3, 360),
            (60, 3, 60),
            (40, 12, 200),
            (9, 9, 360),
            (5, 8, 360),
        ] {
            for clip in [Rect::new(0, 0, n, n), Rect::new(50, 61, 40, 9)] {
                let mut p = Paint(alloc::vec![none; (n * n) as usize], n);
                arc(
                    &mut Canvas::new(&mut p, clip, th),
                    65,
                    65,
                    r,
                    width,
                    30,
                    sweep,
                    col,
                    bg,
                );
                for (i, &px) in p.0.iter().enumerate() {
                    let (x, y) = (i as i32 % n, i as i32 / n);
                    let (fx, fy) = ((x - 65) * 16 + 8, (y - 65) * 16 + 8);
                    let d = isqrt((fx * fx + fy * fy) as u32) as i32;
                    let cov = (r * 16 + 8 - d)
                        .clamp(0, 16)
                        .min((d - (r - width) * 16 + 8).clamp(0, 16));
                    let there = clip.contains(x, y)
                        && cov > 0
                        && (x - 65).abs() <= chord(r + 1, y - 65)
                        && (sweep >= 360 || (angle(x - 65, y - 65) - 30).rem_euclid(360) < sweep);
                    let want = if there {
                        bg.mix(col, cov as u32 * 2)
                    } else {
                        none
                    };
                    assert_eq!(px, want, "r {r} width {width} sweep {sweep}: {x} {y}");
                }
            }
        }
    }

    #[test]
    fn sines_and_angles_agree() {
        assert_eq!(sin_cos(0), (0, 1024));
        assert_eq!(sin_cos(90), (1024, 0));
        assert_eq!(sin_cos(180), (0, -1024));
        assert_eq!(sin_cos(270), (-1024, 0));
        assert_eq!(at(100, 100, 50, 90), (150, 100));
        for deg in [0, 30, 89, 135, 200, 300, 359] {
            let (x, y) = at(0, 0, 400, deg);
            assert!((angle(x, y) - deg).abs() <= 1, "{deg}: {}", angle(x, y));
        }
        for r in (0..5000).chain([65_534, 65_535]) {
            let v: u32 = r * r;
            assert_eq!(isqrt(v), r);
            assert_eq!(isqrt(v + 2 * r), r);
        }
        assert_eq!(isqrt(u32::MAX), 65_535);
        assert_eq!(chord(120, 0), 120);
        assert_eq!(chord(120, 120), 0);
    }
}
