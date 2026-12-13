//! QR codes: encoding (via `qrcodegen-no-heap`) and rendering with automatic
//! choice of module size, quiet zone and error-correction level.

use alloc::vec;
use alloc::vec::Vec;

use qrcodegen_no_heap::{QrCode, QrCodeEcc, Version};

use crate::canvas::Canvas;
use crate::color::{BLACK, WHITE};
use crate::geom::Rect;

/// Highest QR version supported (97×97 modules; 858 bytes at level L).
pub const MAX_VERSION: u8 = 20;
/// Standard quiet zone in modules.
pub const QUIET: i32 = 4;
/// Smallest quiet zone used when the standard one would shrink the modules
/// (the card around the code is white, and so is e-paper around the card).
pub const QUIET_MIN: i32 = 2;

/// An encoded QR code (bit matrix).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Qr {
    size: u8,
    ecc: u8,
    bits: Vec<u8>,
}

/// How a code is placed in a box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QrFit {
    /// Pixels per module (0 = does not fit at all).
    pub scale: i32,
    /// Quiet zone in modules.
    pub quiet: i32,
    /// Side of the white card in pixels.
    pub side: i32,
}

/// Best placement of an `n`-module code in a `box_px` square: the largest
/// module size wins, then the widest quiet zone.
pub fn fit(n: i32, box_px: i32) -> QrFit {
    let s4 = box_px / (n + 2 * QUIET);
    let s2 = box_px / (n + 2 * QUIET_MIN);
    let (scale, quiet) = if s2 > s4 {
        // Use the spare pixels for as much quiet zone as fits.
        let q = ((box_px / s2.max(1) - n) / 2).clamp(QUIET_MIN, QUIET);
        (s2, q)
    } else {
        (s4, QUIET)
    };
    QrFit {
        scale,
        quiet,
        side: (n + 2 * quiet) * scale,
    }
}

impl Qr {
    /// Encode `text` for display in a square of `box_px` pixels.
    ///
    /// The smallest version that holds the text at level L determines the
    /// module size; the error-correction level is then raised (M, Q) as long
    /// as that does not shrink the modules. Returns `None` if the text does
    /// not fit into version [`MAX_VERSION`].
    pub fn encode(text: &str, box_px: i32) -> Option<Qr> {
        let len = Version::new(MAX_VERSION).buffer_len();
        let mut tmp = vec![0u8; len];
        let mut out = vec![0u8; len];
        let mut best: Option<Qr> = None;
        let mut best_scale = 0;
        for (i, ecc) in [QrCodeEcc::Low, QrCodeEcc::Medium, QrCodeEcc::Quartile]
            .into_iter()
            .enumerate()
        {
            let Ok(code) = QrCode::encode_text(
                text,
                &mut tmp,
                &mut out,
                ecc,
                Version::MIN,
                Version::new(MAX_VERSION),
                None,
                false,
            ) else {
                break;
            };
            let n = code.size();
            let scale = fit(n, box_px).scale;
            if best.is_some() && scale < best_scale {
                break;
            }
            let mut bits = vec![0u8; ((n * n + 7) / 8) as usize];
            for y in 0..n {
                for x in 0..n {
                    if code.get_module(x, y) {
                        let k = (y * n + x) as usize;
                        bits[k >> 3] |= 1 << (k & 7);
                    }
                }
            }
            best = Some(Qr {
                size: n as u8,
                ecc: i as u8,
                bits,
            });
            best_scale = scale;
        }
        best
    }

    /// Modules per side.
    pub fn modules(&self) -> i32 {
        self.size as i32
    }

    /// QR version (1 ..= 40).
    pub fn version(&self) -> i32 {
        (self.size as i32 - 17) / 4
    }

    /// Error-correction level: 0 = L, 1 = M, 2 = Q.
    pub fn ecc(&self) -> u8 {
        self.ecc
    }

    /// Is the module at (`x`, `y`) dark?
    pub fn get(&self, x: i32, y: i32) -> bool {
        let n = self.size as i32;
        if x < 0 || y < 0 || x >= n || y >= n {
            return false;
        }
        let k = (y * n + x) as usize;
        self.bits[k >> 3] >> (k & 7) & 1 != 0
    }

    /// Placement in a square box.
    pub fn fit(&self, box_px: i32) -> QrFit {
        fit(self.modules(), box_px)
    }

    /// The rectangle [`Qr::draw`] paints for a given box (white card).
    pub fn card(&self, r: Rect) -> Rect {
        let f = self.fit(r.w.min(r.h));
        Rect::new(
            r.x + (r.w - f.side) / 2,
            r.y + (r.h - f.side) / 2,
            f.side,
            f.side,
        )
    }

    /// Draw black-on-white, centred in `r`, as large as it fits.
    pub fn draw(&self, c: &mut Canvas<'_>, r: Rect) {
        let f = self.fit(r.w.min(r.h));
        if f.scale == 0 {
            return;
        }
        let card = self.card(r);
        if !c.visible(card) {
            return;
        }
        c.round_rect(card, 4.min(f.scale * 2), WHITE, c.th.bg);
        let n = self.modules();
        let ox = card.x + f.quiet * f.scale;
        let oy = card.y + f.quiet * f.scale;
        let clip = c.clip();
        for y in 0..n {
            let py = oy + y * f.scale;
            if py + f.scale <= clip.y || py >= clip.bottom() {
                continue;
            }
            let mut x = 0;
            while x < n {
                if !self.get(x, y) {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < n && self.get(x, y) {
                    x += 1;
                }
                c.fill(
                    Rect::new(ox + start * f.scale, py, (x - start) * f.scale, f.scale),
                    BLACK,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOGIN: &str = "https://cursor.com/loginDeepControl?challenge=AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcde&mode=login&redirectTarget=sand&supportsSelectedTeamLogin=true&uuid=123e4567-e89b-42d3-a456-426614174000";

    #[test]
    fn login_url_gets_3px_modules_and_level_m_in_196() {
        assert!((190..=194).contains(&LOGIN.len()));
        let q = Qr::encode(LOGIN, 196).unwrap();
        let f = q.fit(196);
        assert_eq!((q.version(), q.ecc()), (10, 1));
        assert_eq!((f.scale, f.quiet), (3, 4));
        assert!(f.side <= 196);
    }

    #[test]
    fn sonic_url_gets_4px_modules_in_196() {
        let url =
            "https://microstation.example/w#AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcdefgExampleNet5";
        let q = Qr::encode(url, 196).unwrap();
        let f = q.fit(196);
        assert!(f.scale >= 4, "{f:?} v{}", q.version());
        assert!(f.quiet >= QUIET_MIN);
    }

    #[test]
    fn finder_patterns_present() {
        let q = Qr::encode("hello", 100).unwrap();
        let n = q.modules();
        for (x, y) in [(0, 0), (n - 7, 0), (0, n - 7)] {
            assert!(
                q.get(x, y) && q.get(x + 6, y + 6) && q.get(x + 3, y + 3) && !q.get(x + 1, y + 1)
            );
        }
        assert!(!q.get(-1, 0) && !q.get(n, n));
    }

    #[test]
    fn too_long_is_none() {
        let s = "x".repeat(2000);
        assert!(Qr::encode(&s, 200).is_none());
    }
}
