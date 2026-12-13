//! ChaCha20, Poly1305 and their AEAD (RFC 8439), made for the station's TLS records on the
//! ESP32's Xtensa LX6: the record is read once, not twice, and opened in place.
//!
//! * [`block`]: one ChaCha20 keystream block. On Xtensa the twenty rounds are hand-written
//!   assembly (`xtensa.rs`): fifteen of the sixteen state words stay in registers, one rotation
//!   amount is set once for four quarter rounds; elsewhere [`block_portable`].
//! * Poly1305 in radix 2^26 with 32-bit multiplies only (`MULL` and `MULUH`): each product's
//!   low word and its part above bit 26 are summed separately, so no 64-bit addition with
//!   carries is ever needed (see [`poly_blocks`]).
//! * [`seal_in_place`] / [`open_in_place`]: the AEAD's middle part over whole 64-byte blocks of a
//!   buffer, in place, at any alignment: each block is loaded once (as aligned words), the tag
//!   absorbs it and the keystream is added while it is still in registers or cache.
//! * With the `mbedtls` feature, the C functions of MbedTLS's three modules (`alt`): built with
//!   `MBEDTLS_CHACHA20_ALT`, `MBEDTLS_POLY1305_ALT` and `MBEDTLS_CHACHAPOLY_ALT`, MbedTLS calls
//!   these instead of its own.
//!
//! Constant time: no branch and no memory address depends on a key, the data or the tag.
#![no_std]
// (Xtensa assembly is unstable in rustc; the firmware's toolchain allows it)
#![cfg_attr(target_arch = "xtensa", feature(asm_experimental_arch))]

#[cfg(feature = "mbedtls")]
pub mod alt;
#[cfg(target_arch = "xtensa")]
mod xtensa;

/// "expand 32-byte k"
pub const SIGMA: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];
const M26: u32 = 0x03ff_ffff;
/// The 2^128 bit of a full Poly1305 block, in the top limb.
const HIBIT: u32 = 1 << 24;

#[inline(always)]
fn le(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// The ChaCha20 state for a key, a block counter and a nonce.
pub fn state(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u32; 16] {
    let mut s = [0u32; 16];
    s[..4].copy_from_slice(&SIGMA);
    for i in 0..8 {
        s[4 + i] = le(key, 4 * i);
    }
    s[12] = counter;
    for i in 0..3 {
        s[13 + i] = le(nonce, 4 * i);
    }
    s
}

/// One keystream block of `state` into `ks` (as little-endian words). The counter is not
/// advanced.
#[inline]
pub fn block(state: &[u32; 16], ks: &mut [u32; 16]) {
    #[cfg(target_arch = "xtensa")]
    // SAFETY: both arrays have 16 words
    unsafe {
        xtensa::chacha20_block(state.as_ptr(), ks.as_mut_ptr())
    }
    #[cfg(not(target_arch = "xtensa"))]
    block_portable(state, ks)
}

/// [`block`] in plain Rust (the reference for the assembly; the block function elsewhere).
pub fn block_portable(state: &[u32; 16], ks: &mut [u32; 16]) {
    #[inline(always)]
    fn qr(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
        x[a] = x[a].wrapping_add(x[b]);
        x[d] = (x[d] ^ x[a]).rotate_left(16);
        x[c] = x[c].wrapping_add(x[d]);
        x[b] = (x[b] ^ x[c]).rotate_left(12);
        x[a] = x[a].wrapping_add(x[b]);
        x[d] = (x[d] ^ x[a]).rotate_left(8);
        x[c] = x[c].wrapping_add(x[d]);
        x[b] = (x[b] ^ x[c]).rotate_left(7);
    }
    let mut x = *state;
    for _ in 0..10 {
        qr(&mut x, 0, 4, 8, 12);
        qr(&mut x, 1, 5, 9, 13);
        qr(&mut x, 2, 6, 10, 14);
        qr(&mut x, 3, 7, 11, 15);
        qr(&mut x, 0, 5, 10, 15);
        qr(&mut x, 1, 6, 11, 12);
        qr(&mut x, 2, 7, 8, 13);
        qr(&mut x, 3, 4, 9, 14);
    }
    for i in 0..16 {
        ks[i] = x[i].wrapping_add(state[i]);
    }
}

/// Poly1305's `r` (the clamped first half of the one-time key, four little-endian words) as
/// five 26-bit limbs, then the same limbs shifted left by 6.
#[inline(always)]
fn limbs(r: &[u32; 4]) -> [u32; 10] {
    let l = [
        r[0] & M26,
        ((r[0] >> 26) | (r[1] << 6)) & M26,
        ((r[1] >> 20) | (r[2] << 12)) & M26,
        ((r[2] >> 14) | (r[3] << 18)) & M26,
        r[3] >> 8,
    ];
    [
        l[0],
        l[1],
        l[2],
        l[3],
        l[4],
        l[0] << 6,
        l[1] << 6,
        l[2] << 6,
        l[3] << 6,
        l[4] << 6,
    ]
}

#[inline(always)]
fn mulhi(a: u32, b: u32) -> u32 {
    ((u64::from(a) * u64::from(b)) >> 32) as u32
}

#[inline(always)]
fn x5(v: u32) -> u32 {
    v.wrapping_add(v << 2)
}

/// One Poly1305 block: `h = (h + m) * r` (partly reduced). `m` is the block as four
/// little-endian words, `hibit` [`HIBIT`] for a full block (0 for a final block that carries
/// its own padding byte). `rr` holds `r`'s five 26-bit limbs and the same shifted left by 6.
///
/// Radix 2^26 with 32-bit words only. For every product `p = h_j * r_i` (`h_j < 2^27`,
/// `r_i < 2^26`) it takes `p mod 2^32` (`MULL`) and `floor(p / 2^26)` (`MULUH` of `h_j` and
/// `r_i << 6`). Of a column `d = sum p` (the terms that wrap around the prime are taken five
/// times) the sum of the low words is `d mod 2^32`, the sum of the high parts `g` is
/// `floor(d / 2^26)` minus what the low parts below 2^26 carry, and `d mod 2^32 - g * 2^26`
/// is exactly those low parts' sum (below 26 * 2^26: no wrap). So `d = g * 2^26 + f` with
/// `g, f < 2^32`, found without a single carry between words; the carry out of a column
/// starts the next one.
///
/// The columns are worked one after the other and `rr` is read from memory at each use
/// (volatile: kept out of registers): the five limbs of `h`, four sums and two temporaries
/// fit the fifteen registers a function has on the LX6.
#[inline(always)]
fn poly_step(h: &mut [u32; 5], m: [u32; 4], hibit: u32, rr: &[u32; 10]) {
    let h0 = h[0] + (m[0] & M26);
    let h1 = h[1] + (((m[0] >> 26) | (m[1] << 6)) & M26);
    let h2 = h[2] + (((m[1] >> 20) | (m[2] << 12)) & M26);
    let h3 = h[3] + (((m[2] >> 14) | (m[3] << 18)) & M26);
    let h4 = h[4] + ((m[3] >> 8) | hibit);
    let rp = rr.as_ptr();
    // SAFETY: inside `rr`
    let rd = |i: usize| unsafe { rp.add(i).read_volatile() };
    let (r0, r1, r2, r3, r4) = (rr[0], rr[1], rr[2], rr[3], rr[4]);
    // a column: the carry in, then each term's low word and high part (a wrapped term's five
    // times: `d - g * 2^26` stays the sum of each term's part below 2^26, 21 * 2^26 at most);
    // out the new limb and the carry
    macro_rules! col {
        ($c:expr; $($a:ident * $r:ident [$i:literal] $($wrap:ident)?),*) => {{
            let c: u32 = $c;
            let (mut l, mut g) = (c, c >> 26);
            $(
                let (lo, hi) = ($a.wrapping_mul($r), mulhi($a, rd(5 + $i)));
                let (lo, hi) = col!(@w lo, hi $(, $wrap)?);
                l = l.wrapping_add(lo);
                g += hi;
            )*
            let f = l.wrapping_sub(g << 26);
            (f & M26, g + (f >> 26))
        }};
        (@w $lo:ident, $hi:ident) => { ($lo, $hi) };
        (@w $lo:ident, $hi:ident, $w:ident) => { (x5($lo), x5($hi)) };
    }
    let (n0, c) = col!(0; h0 * r0 [0], h1 * r4 [4] w, h2 * r3 [3] w, h3 * r2 [2] w, h4 * r1 [1] w);
    let (n1, c) = col!(c; h0 * r1 [1], h1 * r0 [0], h2 * r4 [4] w, h3 * r3 [3] w, h4 * r2 [2] w);
    let (n2, c) = col!(c; h0 * r2 [2], h1 * r1 [1], h2 * r0 [0], h3 * r4 [4] w, h4 * r3 [3] w);
    let (n3, c) = col!(c; h0 * r3 [3], h1 * r2 [2], h2 * r1 [1], h3 * r0 [0], h4 * r4 [4] w);
    let (n4, c) = col!(c; h0 * r4 [4], h1 * r3 [3], h2 * r2 [2], h3 * r1 [1], h4 * r0 [0]);
    let n0 = n0 + x5(c);
    *h = [n0 & M26, n1 + (n0 >> 26), n2, n3, n4];
}

/// Poly1305 over `words.len() / 4` blocks given as little-endian words (`h` in 26-bit limbs,
/// `rr` from [`limbs`]): the assembly loop on Xtensa, [`poly_step`] elsewhere.
#[inline]
fn poly_words(h: &mut [u32; 5], rr: &[u32; 10], words: &[u32], hibit: u32) {
    if words.len() < 4 {
        return;
    }
    #[cfg(target_arch = "xtensa")]
    // SAFETY: the lengths are checked; slices of u32 are word-aligned
    unsafe {
        xtensa::poly1305_words(
            h.as_mut_ptr(),
            rr.as_ptr(),
            words.as_ptr(),
            words.len() / 4,
            hibit,
        )
    }
    #[cfg(not(target_arch = "xtensa"))]
    for b in words.as_chunks::<4>().0 {
        poly_step(h, [b[0], b[1], b[2], b[3]], hibit, rr);
    }
}

/// [`poly_step`] block by block, for the board's check of the assembly.
pub fn poly_words_portable(h: &mut [u32; 5], r: &[u32; 4], words: &[u32], hibit: u32) {
    let rr = limbs(r);
    for b in words.as_chunks::<4>().0 {
        poly_step(h, [b[0], b[1], b[2], b[3]], hibit, &rr);
    }
}

/// [`poly_words`] with `r` as four words (the board's check of the assembly).
pub fn poly_words_fast(h: &mut [u32; 5], r: &[u32; 4], words: &[u32], hibit: u32) {
    poly_words(h, &limbs(r), words, hibit);
}

/// Poly1305 over whole 16-byte blocks of `data` (`data.len()` a multiple of 16): `acc` is the
/// accumulator in 26-bit limbs, `r` the clamped key half.
pub fn poly_blocks(r: &[u32; 4], acc: &mut [u32; 5], data: &[u8]) {
    let rr = limbs(r);
    let mut h = *acc;
    let whole = data.len() & !15;
    if data.as_ptr() as usize & 3 == 0 {
        // SAFETY: aligned, `whole` bytes of `data`
        let w = unsafe { core::slice::from_raw_parts(data.as_ptr() as *const u32, whole / 4) };
        poly_words(&mut h, &rr, w, HIBIT);
    } else {
        let mut w = [0u32; 16];
        for c in data[..whole].chunks(64) {
            for (i, x) in w.iter_mut().take(c.len() / 4).enumerate() {
                *x = le(c, 4 * i);
            }
            poly_words(&mut h, &rr, &w[..c.len() / 4], HIBIT);
        }
    }
    *acc = h;
}

/// The last, partial block of a message (1 to 15 bytes): padded with 1 and zeros.
pub fn poly_last(r: &[u32; 4], acc: &mut [u32; 5], data: &[u8]) {
    let mut b = [0u8; 16];
    b[..data.len()].copy_from_slice(data);
    b[data.len()] = 1;
    poly_words(
        acc,
        &limbs(r),
        &[le(&b, 0), le(&b, 4), le(&b, 8), le(&b, 12)],
        0,
    );
}

/// The tag: `acc` reduced mod 2^130 - 5, plus `s` (the second key half, four words).
pub fn poly_tag(acc: &[u32; 5], s: &[u32; 4]) -> [u8; 16] {
    let [mut h0, mut h1, mut h2, mut h3, mut h4] = *acc;
    let mut c = h1 >> 26;
    h1 &= M26;
    h2 += c;
    c = h2 >> 26;
    h2 &= M26;
    h3 += c;
    c = h3 >> 26;
    h3 &= M26;
    h4 += c;
    c = h4 >> 26;
    h4 &= M26;
    h0 += x5(c);
    c = h0 >> 26;
    h0 &= M26;
    h1 += c;
    // h + -p
    let mut g0 = h0 + 5;
    c = g0 >> 26;
    g0 &= M26;
    let mut g1 = h1 + c;
    c = g1 >> 26;
    g1 &= M26;
    let mut g2 = h2 + c;
    c = g2 >> 26;
    g2 &= M26;
    let mut g3 = h3 + c;
    c = g3 >> 26;
    g3 &= M26;
    let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);
    // h if h < p, else h - p (no branch)
    let take_g = (g4 >> 31).wrapping_sub(1);
    let keep_h = !take_g;
    h0 = (h0 & keep_h) | (g0 & take_g);
    h1 = (h1 & keep_h) | (g1 & take_g);
    h2 = (h2 & keep_h) | (g2 & take_g);
    h3 = (h3 & keep_h) | (g3 & take_g);
    h4 = (h4 & keep_h) | (g4 & take_g);
    // mod 2^128, plus s
    let w0 = h0 | (h1 << 26);
    let w1 = (h1 >> 6) | (h2 << 20);
    let w2 = (h2 >> 12) | (h3 << 14);
    let w3 = (h3 >> 18) | (h4 << 8);
    let mut t = [0u8; 16];
    let mut f = u64::from(w0) + u64::from(s[0]);
    t[0..4].copy_from_slice(&(f as u32).to_le_bytes());
    f = u64::from(w1) + u64::from(s[1]) + (f >> 32);
    t[4..8].copy_from_slice(&(f as u32).to_le_bytes());
    f = u64::from(w2) + u64::from(s[2]) + (f >> 32);
    t[8..12].copy_from_slice(&(f as u32).to_le_bytes());
    f = u64::from(w3) + u64::from(s[3]) + (f >> 32);
    t[12..16].copy_from_slice(&(f as u32).to_le_bytes());
    t
}

/// The clamped `r` and the `s` of a one-time key.
pub fn poly_key(key: &[u8]) -> ([u32; 4], [u32; 4]) {
    (
        [
            le(key, 0) & 0x0fff_ffff,
            le(key, 4) & 0x0fff_fffc,
            le(key, 8) & 0x0fff_fffc,
            le(key, 12) & 0x0fff_fffc,
        ],
        [le(key, 16), le(key, 20), le(key, 24), le(key, 28)],
    )
}

/// How many whole 64-byte blocks of `len` bytes at address `addr` [`open_in_place`] and
/// [`seal_in_place`] may take: all of them if the buffer is word-aligned; otherwise as many as
/// leave the aligned word that holds their last bytes inside the buffer (it is read whole).
pub fn whole_blocks(addr: usize, len: usize) -> usize {
    match addr & 3 {
        0 => len / 64,
        m => (len + m).saturating_sub(4) / 64,
    }
}

/// The AEAD's message part, in place: decrypts `n` 64-byte blocks at `p` and absorbs the
/// ciphertext into the tag (`acc`, `r`), one pass over the memory. `st` is the ChaCha20 state;
/// its counter advances by `n`.
///
/// # Safety
/// `p` must be valid for reading and writing `64 * n` bytes and `n <= whole_blocks(p, len)`
/// for the buffer's `len` (an unaligned buffer's last aligned word is read whole).
#[inline]
pub unsafe fn open_in_place(
    st: &mut [u32; 16],
    r: &[u32; 4],
    acc: &mut [u32; 5],
    p: *mut u8,
    n: usize,
) {
    // SAFETY: the caller's
    unsafe { crypt_in_place(st, r, acc, p, n, true) }
}

/// [`open_in_place`]'s twin: encrypts, then absorbs the ciphertext.
///
/// # Safety
/// As [`open_in_place`].
#[inline]
pub unsafe fn seal_in_place(
    st: &mut [u32; 16],
    r: &[u32; 4],
    acc: &mut [u32; 5],
    p: *mut u8,
    n: usize,
) {
    // SAFETY: the caller's
    unsafe { crypt_in_place(st, r, acc, p, n, false) }
}

/// ChaCha20 alone, in place: XORs `n` 64-byte blocks at `p` with the keystream of `st` (its
/// counter advances by `n`), one pass, any alignment, no Poly1305. For a TLS record whose tag
/// is not checked (the station's receive path, `crates/tlsrec`).
///
/// # Safety
/// As [`open_in_place`]: `p` valid for reading and writing `64 * n` bytes and
/// `n <= whole_blocks(p, len)` for the buffer's `len`.
#[inline]
pub unsafe fn xor_in_place(st: &mut [u32; 16], p: *mut u8, n: usize) {
    let mut acc = [0u32; 5];
    // SAFETY: the caller's
    unsafe {
        match p as usize & 3 {
            0 => crypt_at::<0, false>(st, &[0; 4], &mut acc, p, n, true),
            1 => crypt_at::<1, false>(st, &[0; 4], &mut acc, p, n, true),
            2 => crypt_at::<2, false>(st, &[0; 4], &mut acc, p, n, true),
            _ => crypt_at::<3, false>(st, &[0; 4], &mut acc, p, n, true),
        }
    }
}

#[inline]
unsafe fn crypt_in_place(
    st: &mut [u32; 16],
    r: &[u32; 4],
    acc: &mut [u32; 5],
    p: *mut u8,
    n: usize,
    open: bool,
) {
    // (a variant per misalignment: its shifts are constants)
    // SAFETY: the caller's
    unsafe {
        match p as usize & 3 {
            0 => crypt_at::<0, true>(st, r, acc, p, n, open),
            1 => crypt_at::<1, true>(st, r, acc, p, n, open),
            2 => crypt_at::<2, true>(st, r, acc, p, n, open),
            _ => crypt_at::<3, true>(st, r, acc, p, n, open),
        }
    }
}

/// `POLY`: absorb the ciphertext into the tag (the AEAD); `false`: ChaCha20 alone.
#[inline(never)]
unsafe fn crypt_at<const M: usize, const POLY: bool>(
    st: &mut [u32; 16],
    r: &[u32; 4],
    acc: &mut [u32; 5],
    p: *mut u8,
    n: usize,
    open: bool,
) {
    // (no block: nothing to do — an unaligned region would otherwise get its "last m bytes"
    // written into the word before it)
    if n == 0 {
        return;
    }
    let rr = limbs(r);
    let mut h = *acc;
    let mut ks = [0u32; 16];
    let m = M;
    // SAFETY (all accesses below): the words `q[0 .. 16 n]` and, for an unaligned `p`, the
    // word `q[16 n]` lie in the caller's buffer by `whole_blocks`; the word before `p` is
    // never touched (its bytes are read and written one by one).
    unsafe {
        if m == 0 {
            let mut q = p as *mut u32;
            for _ in 0..n {
                block(st, &mut ks);
                st[12] = st[12].wrapping_add(1);
                let mut w = [0u32; 16];
                for (j, x) in w.iter_mut().enumerate() {
                    *x = q.add(j).read();
                }
                let mut o = [0u32; 16];
                for j in 0..16 {
                    o[j] = w[j] ^ ks[j];
                    q.add(j).write(o[j]);
                }
                if POLY {
                    poly_words(&mut h, &rr, if open { &w } else { &o }, HIBIT);
                }
                q = q.add(16);
            }
        } else {
            // A data word at offset 4j is (W[j] >> s) | (W[j + 1] << t) of the aligned words
            // W around it; the keystream word j goes to W[j] as (ks[j] << s) | (ks[j - 1] >> t).
            let (s, t) = (8 * M as u32, 32 - 8 * M as u32);
            let mut q = p.sub(m) as *mut u32;
            // the first aligned word: only its top 4 - m bytes are the buffer's
            let mut cur = 0u32;
            for i in 0..4 - m {
                cur |= u32::from(p.add(i).read()) << (8 * (m + i));
            }
            let mut prev = 0u32;
            for b in 0..n {
                block(st, &mut ks);
                st[12] = st[12].wrapping_add(1);
                let mut w = [0u32; 17];
                w[0] = cur;
                for (j, x) in w.iter_mut().enumerate().skip(1) {
                    *x = q.add(j).read();
                }
                let mut o = [0u32; 17];
                for j in 0..16 {
                    o[j] = w[j] ^ ((ks[j] << s) | (prev >> t));
                    prev = ks[j];
                }
                // the next block's first word, with this block's last m bytes done
                o[16] = w[16] ^ (prev >> t);
                if b == 0 {
                    for i in 0..4 - m {
                        p.add(i).write((o[0] >> (8 * (m + i))) as u8);
                    }
                } else {
                    q.write(o[0]);
                }
                for (j, x) in o.iter().enumerate().take(16).skip(1) {
                    q.add(j).write(*x);
                }
                if POLY {
                    let c = if open { &w } else { &o };
                    let mut d = [0u32; 16];
                    for (j, x) in d.iter_mut().enumerate() {
                        *x = (c[j] >> s) | (c[j + 1] << t);
                    }
                    poly_words(&mut h, &rr, &d, HIBIT);
                }
                cur = w[16];
                q = q.add(16);
            }
            // this region's last m bytes, in the low bytes of the word after it
            let last = cur ^ (prev >> t);
            for i in 0..m {
                (q as *mut u8).add(i).write((last >> (8 * i)) as u8);
            }
        }
    }
    *acc = h;
}

#[cfg(test)]
mod tests;
