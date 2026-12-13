//! Small math helpers (`core` has no `sin`/`cos`/`sqrt` without `std`).

pub const PI: f32 = core::f32::consts::PI;

/// Quarter sine table: `sin(i * 90deg / 16) * 1024`.
const QSIN: [u16; 17] = [
    0, 100, 200, 297, 392, 483, 569, 650, 724, 792, 851, 903, 946, 980, 1004, 1019, 1024,
];

/// Integer sine: `sin(deg) * 1024` for any angle in degrees.
pub fn isin(deg: i32) -> i32 {
    let d = deg.rem_euclid(360);
    let (d, sign) = if d >= 180 { (d - 180, -1) } else { (d, 1) };
    let d = if d > 90 { 180 - d } else { d };
    // 16 segments over 90 degrees, linear interpolation.
    let pos = d * 16;
    let (i, frac) = ((pos / 90) as usize, pos % 90);
    let a = QSIN[i] as i32;
    let b = QSIN[(i + 1).min(16)] as i32;
    sign * (a + (b - a) * frac / 90)
}

/// Integer cosine: `cos(deg) * 1024`.
pub fn icos(deg: i32) -> i32 {
    isin(deg + 90)
}

/// Sine of an angle in radians (error below 0.001).
pub fn sin(x: f32) -> f32 {
    // Reduce to [-PI, PI], then a parabola with one correction step.
    let mut x = x % (2.0 * PI);
    if x > PI {
        x -= 2.0 * PI;
    } else if x < -PI {
        x += 2.0 * PI;
    }
    let y = (4.0 / PI) * x - (4.0 / (PI * PI)) * x * abs(x);
    0.225 * (y * abs(y) - y) + y
}

/// Cosine of an angle in radians.
pub fn cos(x: f32) -> f32 {
    sin(x + PI / 2.0)
}

/// Square root (0 for negative input).
pub fn sqrt(x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    // Bit-level first guess, then Newton steps.
    let mut y = f32::from_bits((x.to_bits() >> 1) + 0x1fbb_4000);
    y = 0.5 * (y + x / y);
    y = 0.5 * (y + x / y);
    0.5 * (y + x / y)
}

/// Absolute value.
pub fn abs(x: f32) -> f32 {
    if x < 0.0 {
        -x
    } else {
        x
    }
}

/// Parses a decimal number such as `-3.25` or `1e3` (what `json::get` returns for numbers).
pub fn parse_f32(s: &str) -> Option<f32> {
    let b = s.trim().as_bytes();
    let mut i = 0;
    let neg = match b.first() {
        Some(b'-') => {
            i = 1;
            true
        }
        Some(b'+') => {
            i = 1;
            false
        }
        _ => false,
    };
    let mut v = 0f32;
    let mut digits = 0;
    while let Some(c @ b'0'..=b'9') = b.get(i).copied() {
        v = v * 10.0 + (c - b'0') as f32;
        i += 1;
        digits += 1;
    }
    if b.get(i) == Some(&b'.') {
        i += 1;
        let mut scale = 0.1f32;
        while let Some(c @ b'0'..=b'9') = b.get(i).copied() {
            v += (c - b'0') as f32 * scale;
            scale *= 0.1;
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return None;
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        let eneg = match b.get(i) {
            Some(b'-') => {
                i += 1;
                true
            }
            Some(b'+') => {
                i += 1;
                false
            }
            _ => false,
        };
        let mut e = 0i32;
        while let Some(c @ b'0'..=b'9') = b.get(i).copied() {
            e = (e * 10 + (c - b'0') as i32).min(60);
            i += 1;
        }
        for _ in 0..e {
            v = if eneg { v / 10.0 } else { v * 10.0 };
        }
    }
    if i != b.len() {
        return None;
    }
    Some(if neg { -v } else { v })
}
