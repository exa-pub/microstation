//! Centre crop to a square and box-filter down to the avatar size, row by row, into RGB565.

use alloc::vec;
use alloc::vec::Vec;

use super::RowSink;

/// RGB888 to RGB565 with rounding.
pub fn rgb565(r: u32, g: u32, b: u32) -> u16 {
    let r = (r * 31 + 127) / 255;
    let g = (g * 63 + 127) / 255;
    let b = (b * 31 + 127) / 255;
    ((r << 11) | (g << 5) | b) as u16
}

/// Takes the rows of a picture in order and produces a square of at most `target` pixels a
/// side: the centred square of the source, every output pixel the average of the source
/// pixels that fall into it (a box filter: exact for whole ratios, and free of the moiré a
/// nearest-neighbour pick gives). A picture smaller than the target keeps its size (the UI
/// scales up). Memory: the output and one row of sums.
pub struct Scaler {
    target: u16,
    /// Left and top of the crop, its side, and the output side.
    x0: u32,
    y0: u32,
    side: u32,
    n: u32,
    sums: Vec<[u32; 3]>,
    counts: Vec<u32>,
    rows_in_bin: u32,
    bin: u32,
    out: Vec<u16>,
    done_rows: u32,
}

impl Scaler {
    pub fn new(target: u16) -> Self {
        Self {
            target: target.max(1),
            x0: 0,
            y0: 0,
            side: 0,
            n: 0,
            sums: Vec::new(),
            counts: Vec::new(),
            rows_in_bin: 0,
            bin: 0,
            out: Vec::new(),
            done_rows: 0,
        }
    }

    fn flush(&mut self) {
        if self.rows_in_bin == 0 || self.bin >= self.n {
            return;
        }
        let at = (self.bin * self.n) as usize;
        for (x, sum) in self.sums.iter_mut().enumerate() {
            let count = (self.counts[x] * self.rows_in_bin).max(1);
            let avg = |v: u32| (v + count / 2) / count;
            self.out[at + x] = rgb565(avg(sum[0]), avg(sum[1]), avg(sum[2]));
            *sum = [0; 3];
        }
        self.rows_in_bin = 0;
        self.done_rows = self.bin + 1;
    }

    /// The finished picture: its side and its pixels (row-major RGB565). `None` if rows are
    /// missing.
    pub fn finish(mut self) -> Option<(u16, Vec<u16>)> {
        self.flush();
        (self.n > 0 && self.done_rows == self.n).then_some((self.n as u16, self.out))
    }
}

impl RowSink for Scaler {
    fn size(&mut self, width: u32, height: u32) -> bool {
        if width == 0 || height == 0 {
            return false;
        }
        self.side = width.min(height);
        self.x0 = (width - self.side) / 2;
        self.y0 = (height - self.side) / 2;
        self.n = self.side.min(u32::from(self.target));
        let n = self.n as usize;
        self.sums = vec![[0; 3]; n];
        self.counts = vec![0; n];
        for x in 0..self.side {
            self.counts[(x * self.n / self.side) as usize] += 1;
        }
        self.out = vec![0; n * n];
        true
    }

    fn row(&mut self, y: u32, rgb: &[u8]) {
        if self.n == 0 || y < self.y0 || y >= self.y0 + self.side {
            return;
        }
        let bin = (y - self.y0) * self.n / self.side;
        if bin != self.bin {
            self.flush();
            self.bin = bin;
        }
        let from = self.x0 as usize * 3;
        let Some(pixels) = rgb.get(from..from + self.side as usize * 3) else {
            return;
        };
        for (x, px) in pixels.as_chunks::<3>().0.iter().enumerate() {
            let sum = &mut self.sums[x * self.n as usize / self.side as usize];
            sum[0] += u32::from(px[0]);
            sum[1] += u32::from(px[1]);
            sum[2] += u32::from(px[2]);
        }
        self.rows_in_bin += 1;
    }
}
