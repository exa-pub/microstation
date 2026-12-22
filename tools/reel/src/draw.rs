//! An RGBA canvas and the few shapes the enclosures are drawn with: rounded rectangles and rings
//! as signed distances, so their edges are anti-aliased against transparency.

pub type Rgb = [u8; 3];
/// Straight (not premultiplied) alpha, as PNG stores it.
pub type Rgba = [u8; 4];

pub const CLEAR: Rgba = [0; 4];

pub const fn hex(v: u32) -> Rgb {
    [(v >> 16) as u8, (v >> 8) as u8, v as u8]
}

pub const fn opaque(c: Rgb) -> Rgba {
    [c[0], c[1], c[2], 255]
}

pub fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    [f(a[0], b[0]), f(a[1], b[1]), f(a[2], b[2])]
}

#[derive(Clone)]
pub struct Img {
    pub w: usize,
    pub h: usize,
    pub px: Vec<Rgba>,
}

impl Img {
    pub fn new(w: usize, h: usize, c: Rgba) -> Self {
        Img {
            w,
            h,
            px: vec![c; w * h],
        }
    }

    /// Lays `c` with opacity `a` (0..1) over the pixel.
    pub fn blend(&mut self, x: usize, y: usize, c: Rgb, a: f32) {
        let p = &mut self.px[y * self.w + x];
        let below = p[3] as f32 / 255.0 * (1.0 - a);
        let out = a + below;
        if out <= 0.0 {
            return;
        }
        let f = |i: usize| ((c[i] as f32 * a + p[i] as f32 * below) / out).round() as u8;
        *p = [f(0), f(1), f(2), (out * 255.0).round() as u8];
    }

    /// A screen with its top left corner at (x, y), each pixel `scale` pixels wide with hard
    /// edges; of a round one only the circle.
    pub fn screen(&mut self, src: &Img, x: usize, y: usize, scale: usize, round: bool) {
        let (w, h) = (src.w * scale, src.h * scale);
        let glass = Shape::new(0.0, 0.0, w as f32, h as f32, w as f32 / 2.0);
        for row in 0..h {
            for col in 0..w {
                let p = src.px[row / scale * src.w + col / scale];
                let a = if round { glass.cover(col, row) } else { 1.0 };
                self.blend(x + col, y + row, [p[0], p[1], p[2]], a);
            }
        }
    }
}

/// A rounded rectangle in canvas pixels (floats: the enclosures are measured in millimetres).
#[derive(Clone, Copy)]
pub struct Shape {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub r: f32,
}

impl Shape {
    pub fn new(x: f32, y: f32, w: f32, h: f32, r: f32) -> Self {
        Shape { x, y, w, h, r }
    }

    pub fn grow(self, d: f32) -> Self {
        Shape::new(
            self.x - d,
            self.y - d,
            self.w + 2.0 * d,
            self.h + 2.0 * d,
            (self.r + d).max(0.0),
        )
    }

    pub fn shift(self, dx: f32, dy: f32) -> Self {
        Shape::new(self.x + dx, self.y + dy, self.w, self.h, self.r)
    }

    /// Signed distance of a pixel centre to the edge (negative inside).
    pub fn dist(&self, px: usize, py: usize) -> f32 {
        let (hx, hy) = (self.w / 2.0, self.h / 2.0);
        let qx = (px as f32 + 0.5 - self.x - hx).abs() - hx + self.r;
        let qy = (py as f32 + 0.5 - self.y - hy).abs() - hy + self.r;
        let out = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
        out + qx.max(qy).min(0.0) - self.r
    }

    /// The share of a pixel inside the shape.
    pub fn cover(&self, px: usize, py: usize) -> f32 {
        (0.5 - self.dist(px, py)).clamp(0.0, 1.0)
    }

    /// The pixels the shape (grown by `pad`) touches, clipped to the canvas.
    fn span(&self, img: &Img, pad: f32) -> (usize, usize, usize, usize) {
        let x0 = (self.x - pad - 1.0).floor().max(0.0) as usize;
        let y0 = (self.y - pad - 1.0).floor().max(0.0) as usize;
        let x1 = ((self.x + self.w + pad + 1.0).ceil() as usize).min(img.w);
        let y1 = ((self.y + self.h + pad + 1.0).ceil() as usize).min(img.h);
        (x0, y0, x1, y1)
    }
}

/// Fills the shape with a colour per pixel (gradients) at opacity `a`.
pub fn fill(img: &mut Img, s: Shape, a: f32, color: impl Fn(usize, usize) -> Rgb) {
    let (x0, y0, x1, y1) = s.span(img, 0.0);
    for y in y0..y1 {
        for x in x0..x1 {
            let c = s.cover(x, y);
            if c > 0.0 {
                img.blend(x, y, color(x, y), c * a);
            }
        }
    }
}

/// A ring of width `width` just inside the shape's edge.
pub fn ring(img: &mut Img, s: Shape, width: f32, c: Rgb, a: f32) {
    let (x0, y0, x1, y1) = s.span(img, 0.0);
    for y in y0..y1 {
        for x in x0..x1 {
            let d = s.dist(x, y);
            let cov = (0.5 - d).min(0.5 + d + width).clamp(0.0, 1.0);
            if cov > 0.0 {
                img.blend(x, y, c, cov * a);
            }
        }
    }
}

/// A soft shadow under the shape: opacity `a` fading out over `blur` pixels.
pub fn shadow(img: &mut Img, s: Shape, blur: f32, a: f32) {
    let (x0, y0, x1, y1) = s.span(img, blur);
    for y in y0..y1 {
        for x in x0..x1 {
            let t = (0.5 - s.dist(x, y) / blur).clamp(0.0, 1.0);
            let k = t * t * (3.0 - 2.0 * t);
            if k > 0.0 {
                img.blend(x, y, [0, 0, 0], k * a);
            }
        }
    }
}

/// A linear gradient from `a` to `b` along the direction `deg` (CSS: 0 = up, 90 = right) over
/// the shape's box.
pub fn gradient(s: Shape, deg: f32, a: Rgb, b: Rgb) -> impl Fn(usize, usize) -> Rgb {
    let (dx, dy) = (deg.to_radians().sin(), -deg.to_radians().cos());
    let half = (s.w * dx.abs() + s.h * dy.abs()) / 2.0;
    let (cx, cy) = (s.x + s.w / 2.0, s.y + s.h / 2.0);
    move |x, y| {
        let t = (((x as f32 + 0.5 - cx) * dx + (y as f32 + 0.5 - cy) * dy) / half + 1.0) / 2.0;
        mix(a, b, t.clamp(0.0, 1.0))
    }
}
