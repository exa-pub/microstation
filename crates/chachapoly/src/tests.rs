//! RFC 8439's test vectors, MbedTLS's own outputs on pseudo-random inputs (`tests/mbedtls.txt`,
//! made by `tests/gen_mbedtls.sh`), every alignment, in place and not, whole and in pieces.
extern crate std;
use std::vec::Vec;

use super::*;

fn h(s: &str) -> Vec<u8> {
    let s: std::string::String = s.chars().filter(|c| !c.is_whitespace()).collect();
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn words_le(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn poly(key: &[u8], data: &[u8]) -> [u8; 16] {
    let (r, s) = poly_key(key);
    let mut acc = [0u32; 5];
    let whole = data.len() & !15;
    poly_blocks(&r, &mut acc, &data[..whole]);
    if whole < data.len() {
        poly_last(&r, &mut acc, &data[whole..]);
    }
    poly_tag(&acc, &s)
}

const KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const SUNSCREEN: &[u8] = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";

#[test]
fn rfc8439_2_3_2_block() {
    let st = state(
        h(KEY).as_slice().try_into().unwrap(),
        1,
        h("000000090000004a00000000").as_slice().try_into().unwrap(),
    );
    let want = h(
        "10f1e7e4d13b5915500fdd1fa32071c4c7d1f4c733c068030422aa9ac3d46c4e
                  d2826446079faa0914c2d705d98b02a2b5129cd1de164eb9cbd083e8a2503c4e",
    );
    let mut ks = [0u32; 16];
    block(&st, &mut ks);
    assert_eq!(words_le(&ks), want);
    block_portable(&st, &mut ks);
    assert_eq!(words_le(&ks), want);
}

#[test]
fn rfc8439_2_5_2_and_a_3_poly1305() {
    assert_eq!(
        poly(
            &h("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b"),
            b"Cryptographic Forum Research Group"
        )
        .to_vec(),
        h("a8061dc1305136c6c22b8baf0c0127a9")
    );
    // A.3, vectors 5 to 11: the cases where h wraps around 2^130 - 5
    let z = "00000000000000000000000000000000";
    let r2 = "02000000000000000000000000000000";
    let r1 = "01000000000000000000000000000000";
    let r10 = "01000000000000000400000000000000";
    let d10 = "e33594d7505e43b90000000000000000 3394d7505e4379cd0100000000000000
               00000000000000000000000000000000 01000000000000000000000000000000";
    let cases: [(&str, &str, &str, &str); 6] = [
        (r2, z, "ffffffffffffffffffffffffffffffff", "03000000000000000000000000000000"),
        (r2, "ffffffffffffffffffffffffffffffff", "02000000000000000000000000000000", "03000000000000000000000000000000"),
        (r1, z, "ffffffffffffffffffffffffffffffff f0ffffffffffffffffffffffffffffff 11000000000000000000000000000000", "05000000000000000000000000000000"),
        (r1, z, "ffffffffffffffffffffffffffffffff fbfefefefefefefefefefefefefefefe 01010101010101010101010101010101", z),
        (r2, z, "fdffffffffffffffffffffffffffffff", "faffffffffffffffffffffffffffffff"),
        (r10, z, d10, "14000000000000005500000000000000"),
    ];
    for (i, (r, s, d, t)) in cases.iter().enumerate() {
        let key = [h(r), h(s)].concat();
        assert_eq!(poly(&key, &h(d)).to_vec(), h(t), "A.3 vector {}", i + 5);
    }
    // vector 11: the first 48 bytes of 10's data
    assert_eq!(
        poly(&[h(r10), h(z)].concat(), &h(d10)[..48]).to_vec(),
        h("13000000000000000000000000000000")
    );
}

/// A plain reference: the portable block function and byte-wise XOR.
fn chacha_ref(key: &[u8], nonce: &[u8], counter: u32, data: &mut [u8]) {
    let mut st = state(key.try_into().unwrap(), counter, nonce.try_into().unwrap());
    let mut ks = [0u32; 16];
    for chunk in data.chunks_mut(64) {
        block_portable(&st, &mut ks);
        st[12] = st[12].wrapping_add(1);
        for (b, k) in chunk.iter_mut().zip(words_le(&ks)) {
            *b ^= k;
        }
    }
}

#[test]
fn rfc8439_2_4_2_cipher() {
    let mut d = SUNSCREEN.to_vec();
    chacha_ref(&h(KEY), &h("000000000000004a00000000"), 1, &mut d);
    assert_eq!(
        d,
        h("6e2e359a2568f98041ba0728dd0d6981e97e7aec1d4360c20a27afccfd9fae0bf91b65c5524733ab8f593dabcd62b357
           1639d624e65152ab8f530c359f0861d807ca0dbf500d6a6156a38e088a22b65e52bc514d16ccf806818ce91ab7793736
           5af90bbf74a35be6b40b8eedf2785e42874d")
    );
}

/// The in-place pass against the reference, at every alignment and many lengths.
#[test]
fn in_place_against_reference() {
    let key = h(KEY);
    let nonce = h("070000004041424344454647");
    let mut rng = Rng(7);
    for m in 0..4 {
        for len in (0..300).chain([1000, 4093, 16384]) {
            // (around the data a pattern that no write of the cipher would leave)
            let mut buf = std::vec![0xa5a5_a5a5u32; len / 4 + 4];
            let base = buf.as_mut_ptr() as *mut u8;
            let data: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            // SAFETY: inside `buf`
            let p = unsafe { base.add(m) };
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), p, len) };
            let n = whole_blocks(p as usize, len);
            assert!(n * 64 <= len);
            let (r, _) = poly_key(&[0x5a; 32]);
            for open in [false, true] {
                let mut st = state(
                    key.as_slice().try_into().unwrap(),
                    1,
                    nonce.as_slice().try_into().unwrap(),
                );
                let mut acc = [0u32; 5];
                // SAFETY: as whole_blocks allows
                unsafe {
                    core::ptr::copy_nonoverlapping(data.as_ptr(), p, len);
                    if open {
                        open_in_place(&mut st, &r, &mut acc, p, n)
                    } else {
                        seal_in_place(&mut st, &r, &mut acc, p, n)
                    }
                }
                let got = unsafe { core::slice::from_raw_parts(p, len) }.to_vec();
                let mut want = data.clone();
                chacha_ref(&key, &nonce, 1, &mut want[..64 * n]);
                assert_eq!(got, want, "m {m} len {len} open {open}");
                assert_eq!(st[12], 1 + n as u32);
                // the bytes around the buffer are untouched
                let all = unsafe { core::slice::from_raw_parts(base, buf.len() * 4) };
                assert!(
                    all[..m].iter().all(|&b| b == 0xa5)
                        && all[m + len..].iter().all(|&b| b == 0xa5),
                    "m {m} len {len}: a byte around the data changed"
                );
                // the tag's accumulator saw the ciphertext
                let ct = if open {
                    &data[..64 * n]
                } else {
                    &want[..64 * n]
                };
                let mut acc2 = [0u32; 5];
                poly_blocks(&r, &mut acc2, ct);
                assert_eq!(poly_tag(&acc, &[0; 4]), poly_tag(&acc2, &[0; 4]));
            }
        }
    }
}

/// ChaCha20 alone in place ([`xor_in_place`]) against the reference, at every alignment.
#[test]
fn xor_in_place_against_reference() {
    let key = h(KEY);
    let nonce = h("070000004041424344454647");
    let mut rng = Rng(11);
    for m in 0..4 {
        for len in (0..200).chain([1000, 1460, 4093, 16384]) {
            // (around the data a pattern that no write of the cipher would leave)
            let mut buf = std::vec![0xa5a5_a5a5u32; len / 4 + 4];
            let base = buf.as_mut_ptr() as *mut u8;
            let data: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            // SAFETY: inside `buf`
            let p = unsafe { base.add(m) };
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), p, len) };
            let n = whole_blocks(p as usize, len);
            let mut st = state(
                key.as_slice().try_into().unwrap(),
                7,
                nonce.as_slice().try_into().unwrap(),
            );
            // SAFETY: as whole_blocks allows
            unsafe { xor_in_place(&mut st, p, n) };
            let got = unsafe { core::slice::from_raw_parts(p, len) }.to_vec();
            let mut want = data.clone();
            chacha_ref(&key, &nonce, 7, &mut want[..64 * n]);
            assert_eq!(got, want, "m {m} len {len}");
            assert_eq!(st[12], 7 + n as u32);
            let all = unsafe { core::slice::from_raw_parts(base, buf.len() * 4) };
            assert!(
                all[..m].iter().all(|&b| b == 0xa5) && all[m + len..].iter().all(|&b| b == 0xa5),
                "m {m} len {len}: a byte around the data changed"
            );
        }
    }
}

struct Rng(u32);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }

    fn fill(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

#[cfg(feature = "mbedtls")]
mod mbedtls {
    use super::*;
    use crate::alt::*;
    use core::mem::zeroed;

    fn fnv(b: &[u8]) -> u64 {
        b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &x| {
            (h ^ u64::from(x)).wrapping_mul(0x100_0000_01b3)
        })
    }

    /// A buffer of `len` bytes at alignment `m`.
    struct At(Vec<u32>, usize, usize);

    impl At {
        fn new(data: &[u8], m: usize) -> At {
            let mut a = At(std::vec![0u32; data.len() / 4 + 2], m, data.len());
            a.bytes().copy_from_slice(data);
            a
        }
        fn ptr(&mut self) -> *mut u8 {
            // SAFETY: inside the vector
            unsafe { (self.0.as_mut_ptr() as *mut u8).add(self.1) }
        }
        fn bytes(&mut self) -> &mut [u8] {
            let (p, n) = (self.ptr(), self.2);
            // SAFETY: inside the vector
            unsafe { core::slice::from_raw_parts_mut(p, n) }
        }
    }

    /// Encrypts at alignment `m`, in place or not, in pieces of the lengths `cuts` gives.
    fn seal(
        key: &[u8],
        nonce: &[u8],
        aad: &[u8],
        pt: &[u8],
        m: usize,
        in_place: bool,
        cuts: &mut Rng,
    ) -> (Vec<u8>, [u8; 16]) {
        let mut ctx: ChachaPolyCtx = unsafe { zeroed() };
        let (mut src, mut dst) = (
            At::new(pt, m),
            At::new(&std::vec![0; pt.len()], (m + 1) % 4),
        );
        let mut tag = [0u8; 16];
        // SAFETY: valid buffers
        unsafe {
            mbedtls_chachapoly_init(&mut ctx);
            mbedtls_chachapoly_setkey(&mut ctx, key.as_ptr());
            mbedtls_chachapoly_starts(&mut ctx, nonce.as_ptr(), 0);
            let (a, b) = aad.split_at(aad.len() / 2);
            mbedtls_chachapoly_update_aad(&mut ctx, a.as_ptr(), a.len());
            mbedtls_chachapoly_update_aad(&mut ctx, b.as_ptr(), b.len());
            let (i, o) = if in_place {
                (src.ptr(), src.ptr())
            } else {
                (src.ptr(), dst.ptr())
            };
            let mut off = 0;
            while off < pt.len() {
                let n = (pt.len() - off).min(1 + cuts.next() as usize % 200);
                assert_eq!(
                    mbedtls_chachapoly_update(&mut ctx, n, i.add(off), o.add(off)),
                    0
                );
                off += n;
            }
            assert_eq!(mbedtls_chachapoly_finish(&mut ctx, tag.as_mut_ptr()), 0);
            mbedtls_chachapoly_free(&mut ctx);
        }
        (
            if in_place {
                src.bytes().to_vec()
            } else {
                dst.bytes().to_vec()
            },
            tag,
        )
    }

    #[test]
    fn rfc8439_2_8_2_aead() {
        let (key, nonce, aad) = (
            h("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f"),
            h("070000004041424344454647"),
            h("50515253c0c1c2c3c4c5c6c7"),
        );
        let want = h("d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d63dbea45e8ca9671282fafb69da92728b
                      1a71de0a9e060b2905d6a5b67ecd3b3692ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc
                      3ff4def08e4b7a9de576d26586cec64b6116");
        let tag = h("1ae10b594f09e26a7e902ecbd0600691");
        for m in 0..4 {
            let mut ctx: ChachaPolyCtx = unsafe { zeroed() };
            let mut buf = At::new(SUNSCREEN, m);
            let mut t = [0u8; 16];
            // SAFETY: valid buffers
            unsafe {
                mbedtls_chachapoly_init(&mut ctx);
                mbedtls_chachapoly_setkey(&mut ctx, key.as_ptr());
                let p = buf.ptr();
                assert_eq!(
                    mbedtls_chachapoly_encrypt_and_tag(
                        &mut ctx,
                        SUNSCREEN.len(),
                        nonce.as_ptr(),
                        aad.as_ptr(),
                        aad.len(),
                        p,
                        p,
                        t.as_mut_ptr()
                    ),
                    0
                );
                assert_eq!(buf.bytes(), &want[..]);
                assert_eq!(t.to_vec(), tag);
                assert_eq!(
                    mbedtls_chachapoly_auth_decrypt(
                        &mut ctx,
                        SUNSCREEN.len(),
                        nonce.as_ptr(),
                        aad.as_ptr(),
                        aad.len(),
                        tag.as_ptr(),
                        p,
                        p
                    ),
                    0
                );
                assert_eq!(buf.bytes(), SUNSCREEN);
                // a wrong tag: refused, the output cleared
                let mut bad = tag.clone();
                bad[15] ^= 1;
                buf.bytes().copy_from_slice(&want);
                assert_eq!(
                    mbedtls_chachapoly_auth_decrypt(
                        &mut ctx,
                        SUNSCREEN.len(),
                        nonce.as_ptr(),
                        aad.as_ptr(),
                        aad.len(),
                        bad.as_ptr(),
                        p,
                        p
                    ),
                    -0x56
                );
                assert!(buf.bytes().iter().all(|&b| b == 0));
                mbedtls_chachapoly_free(&mut ctx);
            }
        }
    }

    #[test]
    fn against_mbedtls() {
        let lines = include_str!("../tests/mbedtls.txt");
        let mut rng = Rng(0x1234_5678);
        let mut cuts = Rng(99);
        let (mut a, mut p, mut c) = (0, 0, 0);
        for line in lines.lines() {
            let f: Vec<&str> = line.split(' ').collect();
            match f[0] {
                "A" => {
                    let len: usize = f[1].parse().unwrap();
                    let alen = rng.next() as usize % 24;
                    assert_eq!(alen, f[2].parse::<usize>().unwrap());
                    let (key, nonce, aad, pt) =
                        (rng.fill(32), rng.fill(12), rng.fill(alen), rng.fill(len));
                    let (tag, sum) = (h(f[3]), u64::from_str_radix(f[4], 16).unwrap());
                    for m in 0..4 {
                        for in_place in [true, false] {
                            let (ct, t) = seal(&key, &nonce, &aad, &pt, m, in_place, &mut cuts);
                            assert_eq!(
                                (t.to_vec(), fnv(&ct)),
                                (tag.clone(), sum),
                                "{line} m {m} in place {in_place}"
                            );
                            // and back, in one call, in place
                            let mut ctx: ChachaPolyCtx = unsafe { zeroed() };
                            let mut buf = At::new(&ct, m);
                            // SAFETY: valid buffers
                            unsafe {
                                mbedtls_chachapoly_init(&mut ctx);
                                mbedtls_chachapoly_setkey(&mut ctx, key.as_ptr());
                                let q = buf.ptr();
                                assert_eq!(
                                    mbedtls_chachapoly_auth_decrypt(
                                        &mut ctx,
                                        len,
                                        nonce.as_ptr(),
                                        aad.as_ptr(),
                                        alen,
                                        t.as_ptr(),
                                        q,
                                        q
                                    ),
                                    0
                                );
                            }
                            assert_eq!(buf.bytes(), &pt[..]);
                        }
                    }
                    a += 1;
                }
                "P" => {
                    let len: usize = f[1].parse().unwrap();
                    assert_eq!(len, rng.next() as usize % 300);
                    let mut key = rng.fill(32);
                    let mut data = rng.fill(len);
                    match f[2] {
                        "1" => key.fill(0xff),
                        "2" => data.fill(0xff),
                        _ => {}
                    }
                    let mut t = [0u8; 16];
                    unsafe {
                        mbedtls_poly1305_mac(key.as_ptr(), data.as_ptr(), len, t.as_mut_ptr())
                    };
                    assert_eq!(t.to_vec(), h(f[3]), "{line}");
                    // in pieces
                    let mut ctx: Poly1305Ctx = unsafe { zeroed() };
                    unsafe {
                        mbedtls_poly1305_init(&mut ctx);
                        mbedtls_poly1305_starts(&mut ctx, key.as_ptr());
                        let mut off = 0;
                        while off < len {
                            let n = (len - off).min(cuts.next() as usize % 40);
                            mbedtls_poly1305_update(&mut ctx, data.as_ptr().add(off), n);
                            off += n;
                        }
                        mbedtls_poly1305_finish(&mut ctx, t.as_mut_ptr());
                    }
                    assert_eq!(t.to_vec(), h(f[3]), "{line} in pieces");
                    p += 1;
                }
                "C" => {
                    let len: usize = f[1].parse().unwrap();
                    assert_eq!(len, rng.next() as usize % 700);
                    let counter: u32 = f[2].parse().unwrap();
                    let _ = if c % 2 == 1 {
                        0xffff_fffe - rng.next() % 4
                    } else {
                        rng.next()
                    };
                    let (key, nonce, pt) = (rng.fill(32), rng.fill(12), rng.fill(len));
                    let sum = u64::from_str_radix(f[3], 16).unwrap();
                    for m in 0..4 {
                        let mut buf = At::new(&pt, m);
                        let q = buf.ptr();
                        unsafe {
                            mbedtls_chacha20_crypt(key.as_ptr(), nonce.as_ptr(), counter, len, q, q)
                        };
                        assert_eq!(fnv(buf.bytes()), sum, "{line} m {m}");
                        // in pieces, out of place
                        let mut out = At::new(&std::vec![0; len], 3 - m);
                        let mut ctx: Chacha20Ctx = unsafe { zeroed() };
                        unsafe {
                            mbedtls_chacha20_init(&mut ctx);
                            mbedtls_chacha20_setkey(&mut ctx, key.as_ptr());
                            mbedtls_chacha20_starts(&mut ctx, nonce.as_ptr(), counter);
                            let (i, o) = (pt.as_ptr(), out.ptr());
                            let mut off = 0;
                            while off < len {
                                let n = (len - off).min(cuts.next() as usize % 150);
                                mbedtls_chacha20_update(&mut ctx, n, i.add(off), o.add(off));
                                off += n;
                            }
                        }
                        assert_eq!(fnv(out.bytes()), sum, "{line} m {m} in pieces");
                    }
                    c += 1;
                }
                _ => panic!("{line}"),
            }
        }
        assert_eq!((a, p, c), (169, 120, 40));
    }

    #[test]
    fn layouts_are_mbedtls() {
        use core::mem::size_of;
        // what C gives MbedTLS's structures: 132 / 72 / 232 bytes with a 32-bit `size_t`
        // (the firmware), 136 / 80 / 240 with a 64-bit one (this host)
        let wide = size_of::<usize>() == 8;
        assert_eq!(size_of::<Chacha20Ctx>(), if wide { 136 } else { 132 });
        assert_eq!(size_of::<Poly1305Ctx>(), if wide { 80 } else { 72 });
        assert_eq!(size_of::<ChachaPolyCtx>(), if wide { 240 } else { 232 });
    }
}
