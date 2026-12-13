//! Reed-Solomon codes over GF(2^6) (the chime: one code symbol is one 6-bit modem symbol) and
//! GF(2^8) (the classic modem: one code symbol is one byte), with errors-and-erasures decoding.
//!
//! * field polynomials `x^6 + x + 1` (0x43, [`Gf64`]) and `x^8 + x^4 + x^3 + x^2 + 1` (0x11d,
//!   [`Gf256`]), primitive element `α = 2`
//! * generator polynomial `g(x) = Π_{i=0}^{p-1} (x - α^i)` (first consecutive root 0)
//! * systematic, shortened: a codeword is `data || parity`, `n = data.len() + p <= q - 1`
//!
//! The decoder corrects `e` errors and `f` erasures whenever `2e + f <= p`.
//! Everything works on fixed-size stack buffers (no allocation).

/// Longest codeword of any field here (GF(256)).
const MAX_N: usize = 255;

/// A field GF(2^m) with its log / antilog tables.
pub trait Field {
    /// Field order minus one: also the longest codeword.
    const Q1: usize;
    /// `α^i` for `i < 2·Q1 + 2`.
    const EXP: &'static [u8; 2 * MAX_N + 2];
    /// `log_α(a)` for `0 < a <= Q1`.
    const LOG: &'static [u8; MAX_N + 1];
}

/// GF(64), polynomial 0x43: the chime's code.
pub struct Gf64;
/// GF(256), polynomial 0x11d: the classic modem's code.
pub struct Gf256;

impl Field for Gf64 {
    const Q1: usize = 63;
    const EXP: &'static [u8; 2 * MAX_N + 2] = &build_exp(63, 0x43);
    const LOG: &'static [u8; MAX_N + 1] = &build_log(63, &build_exp(63, 0x43));
}

impl Field for Gf256 {
    const Q1: usize = 255;
    const EXP: &'static [u8; 2 * MAX_N + 2] = &build_exp(255, 0x11d);
    const LOG: &'static [u8; MAX_N + 1] = &build_log(255, &build_exp(255, 0x11d));
}

const fn build_exp(q1: usize, poly: u16) -> [u8; 2 * MAX_N + 2] {
    let mut exp = [0u8; 2 * MAX_N + 2];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < q1 {
        exp[i] = x as u8;
        exp[i + q1] = x as u8;
        x <<= 1;
        if x & (q1 as u16 + 1) != 0 {
            x ^= poly;
        }
        i += 1;
    }
    exp[2 * q1] = exp[0];
    exp[2 * q1 + 1] = exp[1];
    exp
}

const fn build_log(q1: usize, exp: &[u8; 2 * MAX_N + 2]) -> [u8; MAX_N + 1] {
    let mut log = [0u8; MAX_N + 1];
    let mut i = 0;
    while i < q1 {
        log[exp[i] as usize] = i as u8;
        i += 1;
    }
    log
}

/// Multiplication in the field (operands below its order).
#[inline]
pub fn gf_mul<F: Field>(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        F::EXP[F::LOG[a as usize] as usize + F::LOG[b as usize] as usize]
    }
}

/// `a / b`; `b` must be non-zero.
#[inline]
fn gf_div<F: Field>(a: u8, b: u8) -> u8 {
    debug_assert!(b != 0);
    if a == 0 {
        0
    } else {
        F::EXP[F::LOG[a as usize] as usize + F::Q1 - F::LOG[b as usize] as usize]
    }
}

/// `α^e` for any non-negative exponent.
#[inline]
fn alpha_pow<F: Field>(e: usize) -> u8 {
    F::EXP[e % F::Q1]
}

/// Multiplicative inverse; `a` must be non-zero.
#[inline]
fn gf_inv<F: Field>(a: u8) -> u8 {
    F::EXP[F::Q1 - F::LOG[a as usize] as usize]
}

/// Decoder failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RsError {
    /// Bad arguments (lengths out of range).
    BadParams,
    /// More errors than the code can correct.
    TooManyErrors,
}

/// Compute `parity.len()` parity symbols for `data` (systematic encoding; symbols below the field's order).
///
/// `data.len() + parity.len()` must not exceed `F::Q1`.
pub fn encode<F: Field>(data: &[u8], parity: &mut [u8]) {
    let p = parity.len();
    assert!(p >= 1 && data.len() + p <= F::Q1);
    // generator polynomial, gen[0] is the leading coefficient (monic)
    let mut gen = [0u8; MAX_N + 1];
    gen[0] = 1;
    for i in 0..p {
        // multiply by (x - α^i)
        let a = alpha_pow::<F>(i);
        let mut j = i + 1;
        while j >= 1 {
            gen[j] ^= gf_mul::<F>(gen[j - 1], a);
            j -= 1;
        }
    }
    // LFSR division of data(x)·x^p by gen(x)
    parity.fill(0);
    for &d in data {
        let fb = d ^ parity[0];
        for j in 0..p - 1 {
            parity[j] = parity[j + 1] ^ gf_mul::<F>(fb, gen[j + 1]);
        }
        parity[p - 1] = gf_mul::<F>(fb, gen[p]);
    }
}

fn syndromes<F: Field>(cw: &[u8], p: usize, synd: &mut [u8]) -> bool {
    let mut all_zero = true;
    for (j, s) in synd.iter_mut().enumerate().take(p) {
        let a = alpha_pow::<F>(j);
        let mut acc = 0u8;
        for &c in cw {
            acc = gf_mul::<F>(acc, a) ^ c;
        }
        *s = acc;
        all_zero &= acc == 0;
    }
    all_zero
}

/// Correct `cw` (`data || parity`, `p` parity symbols) in place.
///
/// `erasures` lists positions (indices into `cw`) known to be unreliable;
/// duplicates and out-of-range entries are rejected. Returns the number of
/// symbols that were actually changed.
pub fn decode<F: Field>(cw: &mut [u8], p: usize, erasures: &[u8]) -> Result<usize, RsError> {
    let n = cw.len();
    let f = erasures.len();
    if p == 0 || n > F::Q1 || n <= p || f > p {
        return Err(RsError::BadParams);
    }

    let mut synd = [0u8; MAX_N];
    if syndromes::<F>(cw, p, &mut synd) {
        return Ok(0);
    }

    // Erasure locator Γ(x) = Π (1 - X_k x), coefficients in ascending powers.
    let mut gamma = [0u8; MAX_N + 1];
    gamma[0] = 1;
    let mut seen = [false; MAX_N];
    for (cnt, &pos) in erasures.iter().enumerate() {
        let pos = pos as usize;
        if pos >= n || seen[pos] {
            return Err(RsError::BadParams);
        }
        seen[pos] = true;
        let x = alpha_pow::<F>(n - 1 - pos);
        let mut j = cnt + 1;
        while j >= 1 {
            gamma[j] ^= gf_mul::<F>(gamma[j - 1], x);
            j -= 1;
        }
    }

    // Forney (modified) syndromes T(x) = S(x)Γ(x) mod x^p.
    let mut t = [0u8; MAX_N];
    for k in 0..p {
        let mut acc = 0u8;
        let lim = if k < f { k } else { f };
        for i in 0..=lim {
            acc ^= gf_mul::<F>(gamma[i], synd[k - i]);
        }
        t[k] = acc;
    }

    // Berlekamp-Massey on U_j = T_{f+j}, j = 0 .. p-f-1.
    let m = p - f;
    let u = &t[f..p];
    let mut lambda = [0u8; MAX_N + 1];
    let mut prev = [0u8; MAX_N + 1];
    lambda[0] = 1;
    prev[0] = 1;
    let mut l = 0usize; // current LFSR length
    let mut shift = 1usize; // x-shift applied to `prev`
    let mut b = 1u8; // last non-zero discrepancy
    for r in 0..m {
        let mut delta = u[r];
        for i in 1..=l {
            delta ^= gf_mul::<F>(lambda[i], u[r - i]);
        }
        if delta == 0 {
            shift += 1;
        } else {
            let scale = gf_div::<F>(delta, b);
            if 2 * l <= r {
                let old = lambda;
                for i in 0..=(m - shift.min(m)) {
                    if i + shift <= MAX_N {
                        lambda[i + shift] ^= gf_mul::<F>(scale, prev[i]);
                    }
                }
                prev = old;
                l = r + 1 - l;
                b = delta;
                shift = 1;
            } else {
                for i in 0..=(m - shift.min(m)) {
                    if i + shift <= MAX_N {
                        lambda[i + shift] ^= gf_mul::<F>(scale, prev[i]);
                    }
                }
                shift += 1;
            }
        }
    }
    if 2 * l > m {
        return Err(RsError::TooManyErrors);
    }

    // Combined locator Ψ(x) = Λ(x)Γ(x), degree l + f.
    let deg = l + f;
    let mut psi = [0u8; MAX_N + 1];
    for i in 0..=l {
        if lambda[i] == 0 {
            continue;
        }
        for j in 0..=f {
            psi[i + j] ^= gf_mul::<F>(lambda[i], gamma[j]);
        }
    }
    if deg > p || psi[deg] == 0 && l > 0 {
        return Err(RsError::TooManyErrors);
    }

    // Evaluator Ω(x) = S(x)Ψ(x) mod x^p.
    let mut omega = [0u8; MAX_N];
    for k in 0..p {
        let mut acc = 0u8;
        let lim = if k < deg { k } else { deg };
        for i in 0..=lim {
            acc ^= gf_mul::<F>(psi[i], synd[k - i]);
        }
        omega[k] = acc;
    }

    // Chien search + Forney magnitudes.
    let mut corrected = 0usize;
    let mut roots = 0usize;
    let orig_len = n;
    let mut fixes = [(0u8, 0u8); MAX_N];
    for pos in 0..orig_len {
        let e = n - 1 - pos; // exponent of the locator X = α^e
        let xinv = alpha_pow::<F>(F::Q1 - (e % F::Q1));
        // Ψ(X^-1)
        let mut acc = 0u8;
        let mut i = deg + 1;
        while i > 0 {
            i -= 1;
            acc = gf_mul::<F>(acc, xinv) ^ psi[i];
        }
        if acc != 0 {
            continue;
        }
        // Ω(X^-1)
        let mut om = 0u8;
        let mut i = p;
        while i > 0 {
            i -= 1;
            om = gf_mul::<F>(om, xinv) ^ omega[i];
        }
        // Ψ'(X^-1): formal derivative keeps odd-power terms.
        let mut der = 0u8;
        let xinv2 = gf_mul::<F>(xinv, xinv);
        let mut pw = 1u8; // (X^-1)^(i-1) for odd i
        let mut i = 1;
        while i <= deg {
            der ^= gf_mul::<F>(psi[i], pw);
            pw = gf_mul::<F>(pw, xinv2);
            i += 2;
        }
        if der == 0 {
            return Err(RsError::TooManyErrors);
        }
        // first consecutive root is α^0  =>  e = X · Ω(X^-1) / Ψ'(X^-1)
        let mag = gf_mul::<F>(alpha_pow::<F>(e), gf_mul::<F>(om, gf_inv::<F>(der)));
        fixes[roots] = (pos as u8, mag);
        roots += 1;
        if roots > deg {
            return Err(RsError::TooManyErrors);
        }
    }
    if roots != deg {
        return Err(RsError::TooManyErrors);
    }
    for &(pos, mag) in &fixes[..roots] {
        if mag != 0 {
            cw[pos as usize] ^= mag;
            corrected += 1;
        }
    }

    // Final consistency check: the result must be a codeword.
    if !syndromes::<F>(cw, p, &mut synd) {
        // undo, so the caller can retry with a different erasure set
        for &(pos, mag) in &fixes[..roots] {
            cw[pos as usize] ^= mag;
        }
        return Err(RsError::TooManyErrors);
    }
    Ok(corrected)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() as usize) % n
        }
        /// A field element.
        fn sym<F: Field>(&mut self) -> u8 {
            self.below(F::Q1 + 1) as u8
        }
        /// A non-zero field element.
        fn nonzero<F: Field>(&mut self) -> u8 {
            1 + self.below(F::Q1) as u8
        }
    }

    fn make<F: Field>(rng: &mut Lcg, k: usize, p: usize) -> Vec<u8> {
        let mut cw: Vec<u8> = (0..k).map(|_| rng.sym::<F>()).collect();
        let mut par = std::vec![0u8; p];
        encode::<F>(&cw, &mut par);
        cw.extend_from_slice(&par);
        cw
    }

    fn distinct(rng: &mut Lcg, n: usize, count: usize) -> Vec<usize> {
        let mut v: Vec<usize> = (0..n).collect();
        for i in 0..count {
            let j = i + rng.below(n - i);
            v.swap(i, j);
        }
        v.truncate(count);
        v
    }

    fn field_tables<F: Field>() {
        for a in 1..=F::Q1 {
            let a = a as u8;
            assert_eq!(gf_mul::<F>(a, gf_inv::<F>(a)), 1);
            assert_eq!(gf_div::<F>(a, a), 1);
        }
        // α is primitive: its powers run through all non-zero elements
        let mut seen = [false; MAX_N + 1];
        for e in 0..F::Q1 {
            seen[alpha_pow::<F>(e) as usize] = true;
        }
        assert!(seen[1..=F::Q1].iter().all(|&s| s));
    }

    #[test]
    fn tables() {
        field_tables::<Gf64>();
        field_tables::<Gf256>();
        assert_eq!(gf_mul::<Gf64>(2, 0x20), 0x03);
        assert_eq!(gf_mul::<Gf256>(2, 0x80), 0x1d);
    }

    fn clean<F: Field>(sizes: &[(usize, usize)]) {
        let mut rng = Lcg(1);
        for &(k, p) in sizes {
            let mut cw = make::<F>(&mut rng, k, p);
            let orig = cw.clone();
            assert_eq!(decode::<F>(&mut cw, p, &[]), Ok(0));
            assert_eq!(cw, orig);
        }
    }

    #[test]
    fn clean_codeword_has_zero_syndromes() {
        clean::<Gf64>(&[(1, 16), (25, 25), (31, 31), (28, 28), (40, 23)]);
        clean::<Gf256>(&[(1, 16), (56, 56), (105, 105), (127, 128), (200, 55)]);
    }

    fn errors<F: Field>(sizes: &[(usize, usize)]) {
        let mut rng = Lcg(2);
        for &(k, p) in sizes {
            for trial in 0..60 {
                let orig = make::<F>(&mut rng, k, p);
                let mut cw = orig.clone();
                let nerr = if trial % 3 == 0 { p / 2 } else { rng.below(p / 2 + 1) };
                for &pos in &distinct(&mut rng, k + p, nerr.min(k + p)) {
                    cw[pos] ^= rng.nonzero::<F>();
                }
                let r = decode::<F>(&mut cw, p, &[]);
                assert_eq!(r, Ok(nerr.min(k + p)), "k={k} p={p} nerr={nerr}");
                assert_eq!(cw, orig);
            }
        }
    }

    #[test]
    fn corrects_errors_up_to_half_parity() {
        errors::<Gf64>(&[(1, 16), (25, 25), (24, 24), (30, 29), (31, 31), (10, 7)]);
        errors::<Gf256>(&[(1, 16), (56, 56), (72, 72), (88, 88), (105, 105), (10, 7)]);
    }

    fn errors_and_erasures<F: Field>(sizes: &[(usize, usize)]) {
        let mut rng = Lcg(3);
        for &(k, p) in sizes {
            for trial in 0..200 {
                let n = k + p;
                let orig = make::<F>(&mut rng, k, p);
                let mut cw = orig.clone();
                let f = if trial % 5 == 0 { p } else { rng.below(p + 1) }.min(n);
                let e = if trial % 2 == 0 { (p - f) / 2 } else { rng.below((p - f) / 2 + 1) };
                let e = e.min(n - f);
                let pos = distinct(&mut rng, n, f + e);
                let mut era: Vec<u8> = Vec::new();
                for (i, &q) in pos.iter().enumerate() {
                    if i < f {
                        era.push(q as u8);
                        // erased symbols may or may not actually be wrong
                        if rng.below(4) != 0 {
                            cw[q] = rng.sym::<F>();
                        }
                    } else {
                        cw[q] ^= rng.nonzero::<F>();
                    }
                }
                let r = decode::<F>(&mut cw, p, &era);
                assert!(r.is_ok(), "k={k} p={p} f={f} e={e} -> {r:?}");
                assert_eq!(cw, orig, "k={k} p={p} f={f} e={e}");
            }
        }
    }

    #[test]
    fn corrects_errors_and_erasures() {
        errors_and_erasures::<Gf64>(&[(25, 25), (31, 31), (20, 16), (1, 16), (30, 9)]);
        errors_and_erasures::<Gf256>(&[(56, 56), (105, 105), (20, 16), (1, 16), (30, 9)]);
    }

    fn uncorrectable<F: Field>(k: usize, p: usize, extra: usize) {
        let mut rng = Lcg(4);
        let mut wrong = 0;
        for _ in 0..300 {
            let orig = make::<F>(&mut rng, k, p);
            let mut cw = orig.clone();
            let nerr = p / 2 + 1 + rng.below(extra);
            for &pos in &distinct(&mut rng, k + p, nerr) {
                cw[pos] ^= rng.nonzero::<F>();
            }
            let before = cw.clone();
            match decode::<F>(&mut cw, p, &[]) {
                Ok(_) => wrong += 1, // miscorrection to another codeword
                Err(_) => assert_eq!(cw, before, "failed decode must not modify the word"),
            }
        }
        assert_eq!(wrong, 0);
    }

    #[test]
    fn detects_uncorrectable() {
        // With 12 correctable errors in 50 symbols of GF(64) the miscorrection probability is
        // ~1e-6; with 28 in 112 bytes ~1/28!.
        uncorrectable::<Gf64>(25, 25, 12);
        uncorrectable::<Gf256>(56, 56, 20);
    }

    #[test]
    fn rejects_bad_params() {
        let mut cw = [0u8; 20];
        assert_eq!(decode::<Gf64>(&mut cw, 0, &[]), Err(RsError::BadParams));
        assert_eq!(decode::<Gf64>(&mut cw, 20, &[]), Err(RsError::BadParams));
        cw[3] = 1;
        assert_eq!(decode::<Gf64>(&mut cw, 8, &[20]), Err(RsError::BadParams));
        assert_eq!(decode::<Gf64>(&mut cw, 8, &[1, 1]), Err(RsError::BadParams));
        let mut long = [0u8; 64];
        assert_eq!(decode::<Gf64>(&mut long, 16, &[]), Err(RsError::BadParams));
        assert_eq!(decode::<Gf256>(&mut long, 16, &[]), Ok(0));
    }
}
