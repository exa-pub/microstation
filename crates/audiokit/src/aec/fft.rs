//! A 256-point real FFT for the echo canceller: one 128-point complex radix-2 FFT plus the
//! split step that turns it into the spectrum of 256 real samples.
//!
//! Spectra are 129 bins (DC .. Nyquist), interleaved `[re0, im0, re1, im1, ...]`, 258 values.
//! Scaling as in speexdsp: [`forward`] divides by 256, [`inverse`] does not, so
//! `inverse(forward(x)) == x`. The twiddle tables live in the caller's storage (RAM).

/// Real samples per transform.
pub const N: usize = 256;
/// Complex points of the inner FFT.
const M: usize = N / 2;
/// Bins of a spectrum (DC to Nyquist).
pub const BINS: usize = N / 2 + 1;
/// Values of an interleaved spectrum.
pub const SPEC: usize = 2 * BINS;
/// Values of the twiddle tables: per stage of the complex FFT (`half` = 2, 4 .. 64 points:
/// `e^(-2 pi i k / (2 half))`), forward then inverse, then `e^(-2 pi i k / 256)` for k in
/// 0..=64 for the split step. Interleaved complex.
pub const TWIDDLES: usize = 2 * STAGE_TW + 2 * (M / 2 + 1);
/// Complex twiddles of the stages, interleaved: 2 + 4 + .. + 64 = 126.
const STAGE_TW: usize = 2 * (M - 2);
const SPLIT: usize = 2 * STAGE_TW;

/// Bit-reversed indices of 128 points (7 bits).
static BITREV: [u8; M] = bitrev();

const fn bitrev() -> [u8; M] {
    let mut out = [0u8; M];
    let mut i = 0;
    while i < M {
        let mut b = 0;
        while b < 7 {
            out[i] |= (((i >> b) & 1) << (6 - b)) as u8;
            b += 1;
        }
        i += 1;
    }
    out
}

/// Fills the twiddle tables.
pub fn twiddles(tw: &mut [f32]) {
    let mut off = 0;
    let mut half = 2;
    while half < M {
        for k in 0..half {
            let a = -core::f32::consts::PI * k as f32 / half as f32;
            let (c, s) = (libm::cosf(a), libm::sinf(a));
            tw[off + 2 * k] = c;
            tw[off + 2 * k + 1] = s;
            tw[STAGE_TW + off + 2 * k] = c;
            tw[STAGE_TW + off + 2 * k + 1] = -s;
        }
        off += 2 * half;
        half *= 2;
    }
    for k in 0..=M / 2 {
        let a = -2.0 * core::f32::consts::PI * k as f32 / N as f32;
        tw[SPLIT + 2 * k] = libm::cosf(a);
        tw[SPLIT + 2 * k + 1] = libm::sinf(a);
    }
}

type C = [f32; 2];

/// `a * b + c`: one fused multiply-add on the ESP32's FPU (`madd.s`); Rust does not contract
/// `a * b + c` by itself.
#[inline(always)]
pub(crate) fn madd(a: f32, b: f32, c: f32) -> f32 {
    #[cfg(target_arch = "xtensa")]
    return core::f32::math::mul_add(a, b, c);
    #[cfg(not(target_arch = "xtensa"))]
    return a * b + c;
}

#[inline(always)]
fn cmul(a: &C, w: &C) -> C {
    [
        madd(a[0], w[0], -(a[1] * w[1])),
        madd(a[0], w[1], a[1] * w[0]),
    ]
}

/// Two radix-2 stages (`h` and `2h`) in one pass over groups of `4h` points: the radix-2²
/// butterfly. `w1`, `w2`: the twiddles of the two stages; `s` = 1 forward, -1 inverse
/// (`W_2h^h` = -i or +i).
#[inline(always)]
fn pass2(z: &mut [C], h: usize, w1: &[C], w2: &[C], s: f32) {
    for g in z.chunks_exact_mut(4 * h) {
        let (q0, r) = g.split_at_mut(h);
        let (q1, r) = r.split_at_mut(h);
        let (q2, q3) = r.split_at_mut(h);
        let it = q0
            .iter_mut()
            .zip(q1.iter_mut())
            .zip(q2.iter_mut())
            .zip(q3.iter_mut());
        for ((((p0, p1), p2), p3), (w1, w2)) in it.zip(w1.iter().zip(w2)) {
            let b1 = cmul(p1, w1);
            let b3 = cmul(p3, w1);
            let a0 = [p0[0] + b1[0], p0[1] + b1[1]];
            let a1 = [p0[0] - b1[0], p0[1] - b1[1]];
            let a2 = [p2[0] + b3[0], p2[1] + b3[1]];
            let a3 = [p2[0] - b3[0], p2[1] - b3[1]];
            let c = cmul(&a2, w2);
            let d = cmul(&a3, w2);
            let d = [s * d[1], -s * d[0]];
            *p0 = [a0[0] + c[0], a0[1] + c[1]];
            *p2 = [a0[0] - c[0], a0[1] - c[1]];
            *p1 = [a1[0] + d[0], a1[1] + d[1]];
            *p3 = [a1[0] - d[0], a1[1] - d[1]];
        }
    }
}

/// Stages 1 and 2 of four points (twiddles 1 and -i, or +i for `s` = -1).
#[inline(always)]
fn first(x0: C, x1: C, x2: C, x3: C, s: f32) -> [C; 4] {
    let a0 = [x0[0] + x1[0], x0[1] + x1[1]];
    let a1 = [x0[0] - x1[0], x0[1] - x1[1]];
    let a2 = [x2[0] + x3[0], x2[1] + x3[1]];
    let a3 = [x2[0] - x3[0], x2[1] - x3[1]];
    let d = [s * a3[1], -s * a3[0]];
    [
        [a0[0] + a2[0], a0[1] + a2[1]],
        [a1[0] + d[0], a1[1] + d[1]],
        [a0[0] - a2[0], a0[1] - a2[1]],
        [a1[0] - d[0], a1[1] - d[1]],
    ]
}

/// Stages 3 to 7 of the 128-point complex FFT (decimation in time, stages merged in pairs),
/// in place, with the stage twiddles `tw` (forward or inverse); `s` = 1 forward, -1 inverse.
#[inline(never)]
#[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
#[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
fn stages(z: &mut [C], tw: &[f32], s: f32) {
    let tw = tw.as_chunks::<2>().0;
    // Stage twiddles: half = 2 at 0, 4 at 2, 8 at 6, 16 at 14, 32 at 30, 64 at 62.
    pass2(z, 4, &tw[2..6], &tw[6..14], s);
    pass2(z, 16, &tw[14..30], &tw[30..62], s);
    let (lo, hi) = z.split_at_mut(M / 2);
    for ((a, b), w) in lo.iter_mut().zip(hi.iter_mut()).zip(&tw[62..126]) {
        let t = cmul(b, w);
        *b = [a[0] - t[0], a[1] - t[1]];
        *a = [a[0] + t[0], a[1] + t[1]];
    }
}

/// Spectrum of the 256 samples `x` into `out` (258 values), divided by 256.
#[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
#[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
pub fn forward(x: &[f32], out: &mut [f32], tw: &[f32]) {
    let out = &mut out[..SPEC];
    // The 128 complex points x[2k] + i x[2k+1], read in bit-reversed order by the first pass.
    let xs: &[C; M] = x[..N].as_chunks::<2>().0.try_into().unwrap();
    let at = |k: u8| xs[usize::from(k) & (M - 1)];
    let z = &mut out[..N].as_chunks_mut::<2>().0;
    for (g, b) in z
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(BITREV.as_chunks::<4>().0)
    {
        *g = first(at(b[0]), at(b[1]), at(b[2]), at(b[3]), 1.0);
    }
    stages(z, &tw[..STAGE_TW], 1.0);
    let w = &tw[SPLIT..].as_chunks::<2>().0[1..M / 2];
    // Split: X[k] = (Z[k] + conj Z[M-k]) / 2 - i/2 W^k (Z[k] - conj Z[M-k]) for k = 1..63 and
    // X[M-k] = conj(e - q) / 2 alongside (W^(M-k) = -conj(W^k)).
    let s = 0.5 / N as f32;
    let o = out.as_chunks_mut::<2>().0;
    let z0 = o[0];
    o[0] = [(z0[0] + z0[1]) * 2.0 * s, 0.0];
    o[M] = [(z0[0] - z0[1]) * 2.0 * s, 0.0];
    let zm = o[M / 2];
    o[M / 2] = [zm[0] * 2.0 * s, -zm[1] * 2.0 * s];
    let (lo, hi) = o[1..M].split_at_mut(M / 2 - 1);
    for ((a, b), w) in lo.iter_mut().zip(hi[1..].iter_mut().rev()).zip(w) {
        // e = Z[k] + conj Z[j], d = Z[k] - conj Z[j], q = -i W^k d
        let (er, ei) = (a[0] + b[0], a[1] - b[1]);
        let (dr, di) = (a[0] - b[0], a[1] + b[1]);
        let (pr, pi) = (madd(w[0], dr, -(w[1] * di)), madd(w[0], di, w[1] * dr));
        let (qr, qi) = (pi, -pr);
        *a = [(er + qr) * s, (ei + qi) * s];
        *b = [(er - qr) * s, (qi - ei) * s];
    }
}

/// Samples (256, into `out`) of the spectrum `x` (258 values), not scaled: `inverse(forward(v))
/// == v`. `x` is left unchanged.
#[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
#[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
pub fn inverse(x: &[f32], out: &mut [f32], tw: &[f32]) {
    // Z[k] = Xe[k] + i Xo[k] with Xe = X[k] + conj X[M-k], Xo = (X[k] - conj X[M-k]) W^-k
    // (both twice their true value, which with the unscaled 128-point inverse makes the
    // result 256 times the true inverse, as speexdsp's).
    let w = &tw[SPLIT..].as_chunks::<2>().0[1..M / 2];
    let xs = &x[..SPEC].as_chunks::<2>().0;
    // Written in bit-reversed order, for the first pass of the FFT.
    let o: &mut [C; M] = out[..N].as_chunks_mut::<2>().0.try_into().unwrap();
    let r = |k: usize| usize::from(BITREV[k]) & (M - 1);
    o[0] = [xs[0][0] + xs[M][0], xs[0][0] - xs[M][0]];
    o[r(M / 2)] = [2.0 * xs[M / 2][0], -2.0 * xs[M / 2][1]];
    for (k, ((a, b), w)) in xs[1..M / 2]
        .iter()
        .zip(xs[M / 2 + 1..M].iter().rev())
        .zip(w)
        .enumerate()
    {
        let k = k + 1;
        let (er, ei) = (a[0] + b[0], a[1] - b[1]);
        let (dr, di) = (a[0] - b[0], a[1] + b[1]);
        // o = d * conj(W^k); Z[k] = e + i o; Z[M-k] = conj(e) + i conj(o)
        let (or, oi) = (madd(dr, w[0], di * w[1]), madd(di, w[0], -(dr * w[1])));
        o[r(k)] = [er - oi, ei + or];
        o[r(M - k)] = [er + oi, or - ei];
    }
    for g in o.as_chunks_mut::<4>().0 {
        *g = first(g[0], g[1], g[2], g[3], -1.0);
    }
    stages(o, &tw[STAGE_TW..SPLIT], -1.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    fn dft(x: &[f32]) -> Vec<(f64, f64)> {
        (0..BINS)
            .map(|k| {
                let mut s = (0.0f64, 0.0f64);
                for (n, &v) in x.iter().enumerate() {
                    let a = -2.0 * std::f64::consts::PI * (k * n) as f64 / N as f64;
                    s.0 += v as f64 * a.cos();
                    s.1 += v as f64 * a.sin();
                }
                (s.0 / N as f64, s.1 / N as f64)
            })
            .collect()
    }

    #[test]
    fn matches_the_dft_and_inverts() {
        let mut tw = vec![0.0; TWIDDLES];
        twiddles(&mut tw);
        let mut seed = 1u32;
        let x: Vec<f32> = (0..N)
            .map(|i| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                ((seed >> 16) as f32 / 32768.0 - 1.0) * 1000.0 + (i as f32 * 0.3).sin() * 500.0
            })
            .collect();
        let mut spec = vec![0.0; SPEC];
        forward(&x, &mut spec, &tw);
        let want = dft(&x);
        let mut err = 0.0f64;
        for k in 0..BINS {
            err = err.max((spec[2 * k] as f64 - want[k].0).abs());
            err = err.max((spec[2 * k + 1] as f64 - want[k].1).abs());
        }
        assert!(err < 1e-3, "forward error {err}");
        let mut back = vec![0.0; N];
        inverse(&spec, &mut back, &tw);
        let e = x
            .iter()
            .zip(&back)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f32::max);
        assert!(e < 0.05, "round trip error {e}");
    }
}
