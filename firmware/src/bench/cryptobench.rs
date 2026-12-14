//! Bring-up: `cbench [RECORDS]` — what the record ciphers of a TLS session cost on this board.
//!
//! Runs where the sessions run: on the PRO core, in a task of the main executor (the console
//! task is a sibling of the network task and of the station's task, which is where
//! `mbedtls_ssl_read` decrypts), with the radio's interrupts and driver thread going on as
//! always. Every figure is for 16 kB records (the largest a TLS peer sends): with the record
//! in internal RAM, and in PSRAM — where MbedTLS's record buffers really are (`mem.rs` sends C
//! allocations of 256 bytes and more there) — once with one record over and over (it stays in
//! the 32 kB cache) and once with four in turn (every line is fetched from the chip and
//! written back: the other end of what a session sees, whose record buffer shares the cache
//! with the socket's buffer and the reader's).
//!
//! * the three AEAD suites through MbedTLS's cipher layer, the call the record layer makes
//!   (`mbedtls_cipher_auth_encrypt_ext` / `..._decrypt_ext`, in place, 5 bytes of header as
//!   associated data);
//! * their parts: AES-128 block by block as the library is built, the same blocks on the
//!   chip's AES accelerator (registers written here, key loaded once), SHA-256;
//! * the copies a received byte goes through (`memcpy` of a record between the two kinds of
//!   RAM).
use core::ffi::c_int;
use core::mem::zeroed;

use embassy_time::{Instant, Timer};
use mbedtls_rs::sys::*;

const RECORD: usize = 16384;
const TAG: usize = 16;

fn kbs(bytes: usize, us: u64) -> u64 {
    bytes as u64 * 1000 / us.max(1)
}

/// One AEAD suite: `n` records (those of `bufs` in turn) sealed and opened in place. Returns
/// microseconds (seal, open).
unsafe fn aead(
    kind: mbedtls_cipher_type_t,
    key_bits: c_int,
    bufs: &[*mut u8],
    n: usize,
    ctx: Option<crate::mem::CPolicy>,
) -> Option<(u64, u64)> {
    unsafe {
        let info = mbedtls_cipher_info_from_type(kind);
        if info.is_null() {
            return None;
        }
        // (MbedTLS allocates the cipher's context — AES's key schedule and GHASH's table,
        // ChaCha20's and Poly1305's state — from the C heap: PSRAM for 256 bytes and more,
        // internal RAM below that, unless told otherwise. AES-GCM's are 400 and 290 bytes,
        // ChaCha20-Poly1305's 232.)
        if let Some(policy) = ctx {
            crate::mem::set_c_policy(policy);
        }
        let key = [0x42u8; 32];
        let (iv, ad) = ([7u8; 12], [0x17u8, 3, 3, 0x40, 0x10]);
        let mut enc: mbedtls_cipher_context_t = zeroed();
        let mut dec: mbedtls_cipher_context_t = zeroed();
        let mut ok = true;
        for (ctx, op) in [
            (&mut enc, mbedtls_operation_t_MBEDTLS_ENCRYPT),
            (&mut dec, mbedtls_operation_t_MBEDTLS_DECRYPT),
        ] {
            mbedtls_cipher_init(ctx);
            ok &= mbedtls_cipher_setup(ctx, info) == 0
                && mbedtls_cipher_setkey(ctx, key.as_ptr(), key_bits, op) == 0;
        }
        crate::mem::set_c_policy(crate::mem::CPolicy::BySize);
        let (mut seal, mut open, mut len) = (0u64, 0u64, 0usize);
        for i in 0..n {
            if !ok {
                break;
            }
            let buf = bufs[i % bufs.len()];
            let t = Instant::now();
            ok &= mbedtls_cipher_auth_encrypt_ext(
                &mut enc,
                iv.as_ptr(),
                iv.len(),
                ad.as_ptr(),
                ad.len(),
                buf,
                RECORD,
                buf,
                RECORD + TAG,
                &mut len,
                TAG,
            ) == 0;
            seal += t.elapsed().as_micros();
            let t = Instant::now();
            ok &= mbedtls_cipher_auth_decrypt_ext(
                &mut dec,
                iv.as_ptr(),
                iv.len(),
                ad.as_ptr(),
                ad.len(),
                buf,
                RECORD + TAG,
                buf,
                RECORD,
                &mut len,
                TAG,
            ) == 0;
            open += t.elapsed().as_micros();
        }
        mbedtls_cipher_free(&mut enc);
        mbedtls_cipher_free(&mut dec);
        ok.then_some((seal, open))
    }
}

/// AES-128, one record block by block: MbedTLS's block function, then the accelerator.
/// Returns microseconds (library, accelerator) and whether both gave the same blocks.
unsafe fn aes_blocks(buf: *mut u8, n: usize) -> (u64, u64, bool) {
    unsafe {
        let key = [0x42u8; 16];
        let mut ctx: mbedtls_aes_context = zeroed();
        mbedtls_aes_init(&mut ctx);
        mbedtls_aes_setkey_enc(&mut ctx, key.as_ptr(), 128);
        let mut first = [0u8; 16];
        first.copy_from_slice(core::slice::from_raw_parts(buf, 16));
        let mut soft = first;
        mbedtls_aes_crypt_ecb(
            &mut ctx,
            MBEDTLS_AES_ENCRYPT as c_int,
            first.as_ptr(),
            soft.as_mut_ptr(),
        );
        let t = Instant::now();
        for _ in 0..n {
            for b in 0..RECORD / 16 {
                let p = buf.add(b * 16);
                mbedtls_aes_crypt_ecb(&mut ctx, MBEDTLS_AES_ENCRYPT as c_int, p, p);
            }
        }
        let lib = t.elapsed().as_micros();
        mbedtls_aes_free(&mut ctx);

        // the accelerator (the ESP32's register layout; not measured on the S3)
        #[cfg(feature = "chip-esp32")]
        {
            // the accelerator: its clock stays on while `_on` lives
            let _on = esp_hal::aes::Aes::new(esp_hal::peripherals::AES::steal());
            let regs = esp_hal::peripherals::AES::regs();
            for (i, w) in key.chunks(4).enumerate() {
                regs.key(i)
                    .write(|r| r.bits(u32::from_le_bytes(w.try_into().unwrap())));
            }
            regs.mode().write(|r| r.bits(0)); // AES-128, encrypt
            let block = |p: *mut u8| {
                let words = p.cast::<[u8; 4]>();
                for i in 0..4 {
                    regs.text(i)
                        .write(|r| r.bits(u32::from_le_bytes(words.add(i).read_unaligned())));
                }
                regs.start().write(|r| r.start().set_bit());
                while !regs.idle().read().idle().bit_is_set() {}
                for i in 0..4 {
                    words
                        .add(i)
                        .write_unaligned(regs.text(i).read().bits().to_le_bytes());
                }
            };
            let mut hard = first;
            block(hard.as_mut_ptr());
            let t = Instant::now();
            for _ in 0..n {
                for b in 0..RECORD / 16 {
                    block(buf.add(b * 16));
                }
            }
            (lib, t.elapsed().as_micros(), hard == soft)
        }
        #[cfg(not(feature = "chip-esp32"))]
        {
            let _ = (first, soft);
            (lib, 0, true)
        }
    }
}

pub async fn run(records: usize) {
    let n = records.clamp(4, 64) & !3;
    let bytes = n * RECORD;
    // (u32 elements: the accelerator's loop reads words)
    let mut int: allocator_api2::vec::Vec<u32, esp_alloc::InternalMemory> =
        allocator_api2::vec::Vec::new_in(esp_alloc::InternalMemory);
    let mut ext: allocator_api2::vec::Vec<u32, esp_alloc::ExternalMemory> =
        allocator_api2::vec::Vec::new_in(esp_alloc::ExternalMemory);
    // one record in internal RAM; in PSRAM four to work on and four to copy to
    const SLOT: usize = RECORD + TAG;
    if int.try_reserve_exact(SLOT / 4).is_err() || ext.try_reserve_exact(8 * SLOT / 4).is_err() {
        log::warn!("cbench: no memory for the records");
        return;
    }
    int.resize(SLOT / 4, 0x5a5a_a5a5);
    ext.resize(8 * SLOT / 4, 0x5a5a_a5a5);
    let (pi, pe) = (int.as_mut_ptr().cast::<u8>(), ext.as_mut_ptr().cast::<u8>());
    let slot = |i: usize| unsafe { pe.add(i * SLOT) };
    let four = [slot(0), slot(1), slot(2), slot(3)];
    let places: [(&str, &[*mut u8]); 3] = [
        ("internal RAM", &[pi]),
        ("PSRAM, 1 record", &four[..1]),
        ("PSRAM, 4 in turn", &four),
    ];
    log::info!(
        "cbench: {n} records of {RECORD} B, on {:?} in the main executor; kB/s to seal / to open",
        esp_hal::system::Cpu::current()
    );
    for (name, kind, bits) in [
        (
            "AES-128-GCM",
            mbedtls_cipher_type_t_MBEDTLS_CIPHER_AES_128_GCM,
            128,
        ),
        (
            "AES-256-GCM",
            mbedtls_cipher_type_t_MBEDTLS_CIPHER_AES_256_GCM,
            256,
        ),
        (
            "ChaCha20-Poly1305",
            mbedtls_cipher_type_t_MBEDTLS_CIPHER_CHACHA20_POLY1305,
            256,
        ),
    ] {
        for (place, bufs) in places {
            match unsafe { aead(kind, bits, bufs, n, None) } {
                Some((seal, open)) => log::info!(
                    "cbench: {name:17} {place:16}: {:5} / {:5} kB/s ({} us to open one record)",
                    kbs(bytes, seal),
                    kbs(bytes, open),
                    open / n as u64
                ),
                None => log::info!("cbench: {name}: not in this build, or it failed"),
            }
            Timer::after_millis(20).await;
        }
    }
    // the same with the ciphers' contexts in internal RAM, and in PSRAM
    for (name, kind, bits) in [
        (
            "AES-128-GCM",
            mbedtls_cipher_type_t_MBEDTLS_CIPHER_AES_128_GCM,
            128,
        ),
        (
            "ChaCha20-Poly1305",
            mbedtls_cipher_type_t_MBEDTLS_CIPHER_CHACHA20_POLY1305,
            256,
        ),
    ] {
        for (place, bufs) in places {
            for (policy, where_) in [
                (crate::mem::CPolicy::Internal, "internal RAM"),
                (crate::mem::CPolicy::External, "PSRAM"),
            ] {
                if let Some((seal, open)) = unsafe { aead(kind, bits, bufs, n, Some(policy)) } {
                    log::info!(
                        "cbench: {name:17} {place:16}: {:5} / {:5} kB/s with the cipher's context in {where_}",
                        kbs(bytes, seal),
                        kbs(bytes, open),
                    );
                }
                Timer::after_millis(20).await;
            }
        }
    }
    for (place, p) in [("internal RAM", pi), ("PSRAM, 1 record", pe)] {
        let (lib, hw, same) = unsafe { aes_blocks(p, n) };
        log::info!(
            "cbench: AES-128 blocks    {place:16}: library {} kB/s, accelerator {} kB/s (same result: {same})",
            kbs(bytes, lib),
            kbs(bytes, hw)
        );
        Timer::after_millis(20).await;
        let mut digest = [0u8; 32];
        let t = Instant::now();
        for _ in 0..n {
            unsafe { mbedtls_sha256(p, RECORD, digest.as_mut_ptr(), 0) };
        }
        log::info!(
            "cbench: SHA-256           {place:16}: {} kB/s",
            kbs(bytes, t.elapsed().as_micros())
        );
        Timer::after_millis(20).await;
    }
    // (inside the one internal record: its halves)
    let half = unsafe { pi.add(RECORD / 2) };
    for (name, len, pairs) in [
        ("internal -> internal", RECORD / 2, [(pi, half); 4]),
        (
            "internal -> PSRAM (4 in turn)",
            RECORD,
            [0, 1, 2, 3].map(|i| (pi, slot(i))),
        ),
        ("PSRAM -> PSRAM (1 record)", RECORD, [(slot(0), slot(4)); 4]),
        (
            "PSRAM -> PSRAM (4 in turn)",
            RECORD,
            [0, 1, 2, 3].map(|i| (slot(i), slot(4 + i))),
        ),
        (
            "PSRAM (4 in turn) -> internal",
            RECORD,
            [0, 1, 2, 3].map(|i| (slot(i), pi)),
        ),
    ] {
        let t = Instant::now();
        for i in 0..bytes / len {
            let (from, to) = pairs[i % 4];
            unsafe { core::ptr::copy_nonoverlapping(from, to, len) };
        }
        log::info!(
            "cbench: copy {name:30}: {} kB/s",
            kbs(bytes, t.elapsed().as_micros())
        );
        Timer::after_millis(20).await;
    }
    log::info!("cbench: done");
}

/// `cbench N split`: ChaCha20-Poly1305 as the record layer opens a record, next to its two
/// halves alone — the ChaCha20 keystream over the record, and the Poly1305 tag over it — on
/// the same 16 kB records, in internal RAM and in PSRAM (one record, and four in turn).
pub async fn split(n: usize) {
    let n = n.clamp(4, 256);
    let bytes = n * RECORD;
    const SLOT: usize = RECORD + TAG;
    let mut int: allocator_api2::vec::Vec<u32, esp_alloc::InternalMemory> =
        allocator_api2::vec::Vec::new_in(esp_alloc::InternalMemory);
    let mut ext: allocator_api2::vec::Vec<u32, esp_alloc::ExternalMemory> =
        allocator_api2::vec::Vec::new_in(esp_alloc::ExternalMemory);
    // (a word more: the records are also opened one byte further on)
    if int.try_reserve_exact(SLOT / 4 + 1).is_err()
        || ext.try_reserve_exact(4 * SLOT / 4 + 1).is_err()
    {
        log::warn!("cbench: no memory for the records");
        return;
    }
    int.resize(SLOT / 4 + 1, 0x5a5a_a5a5);
    ext.resize(4 * SLOT / 4 + 1, 0x5a5a_a5a5);
    let (pi, pe) = (int.as_mut_ptr().cast::<u8>(), ext.as_mut_ptr().cast::<u8>());
    let four = [0, 1, 2, 3].map(|i| unsafe { pe.add(i * SLOT) });
    let places: [(&str, &[*mut u8]); 3] = [
        ("internal RAM", &[pi]),
        ("PSRAM, 1 record", &four[..1]),
        ("PSRAM, 4 in turn", &four),
    ];
    log::info!(
        "cbench split: {n} records of {RECORD} B on {:?}; kB/s and us per record",
        esp_hal::system::Cpu::current()
    );
    let key = [0x42u8; 32];
    let nonce = [7u8; 12];
    for (place, bufs) in places {
        let sealed = unsafe {
            aead(
                mbedtls_cipher_type_t_MBEDTLS_CIPHER_CHACHA20_POLY1305,
                256,
                bufs,
                n,
                None,
            )
        };
        Timer::after_millis(10).await;
        let t = Instant::now();
        for i in 0..n {
            let b = bufs[i % bufs.len()];
            unsafe { mbedtls_chacha20_crypt(key.as_ptr(), nonce.as_ptr(), 1, RECORD, b, b) };
        }
        let chacha = t.elapsed().as_micros();
        Timer::after_millis(10).await;
        let mut mac = [0u8; 16];
        let t = Instant::now();
        for i in 0..n {
            let b = bufs[i % bufs.len()];
            unsafe { mbedtls_poly1305_mac(key.as_ptr(), b, RECORD, mac.as_mut_ptr()) };
        }
        let poly = t.elapsed().as_micros();
        let open = sealed.map_or(0, |(_, o)| o);
        // the same one byte off a word boundary, where a TLS record's data is (`in_msg` is
        // 13 bytes into MbedTLS's record buffer)
        let odd: [*mut u8; 4] = core::array::from_fn(|i| unsafe { bufs[i % bufs.len()].add(1) });
        let open1 = unsafe {
            aead(
                mbedtls_cipher_type_t_MBEDTLS_CIPHER_CHACHA20_POLY1305,
                256,
                &odd[..bufs.len()],
                n,
                None,
            )
        }
        .map_or(0, |(_, o)| o);
        log::info!(
            "cbench split {place:16}: AEAD open {} kB/s ({} us), at +1 {} kB/s ({} us); ChaCha20 alone {} kB/s ({} us); Poly1305 alone {} kB/s ({} us)",
            kbs(bytes, open),
            open / n as u64,
            kbs(bytes, open1),
            open1 / n as u64,
            kbs(bytes, chacha),
            chacha / n as u64,
            kbs(bytes, poly),
            poly / n as u64,
        );
        Timer::after_millis(20).await;
    }
}

/// `cbench check`: MbedTLS's self-tests of ChaCha20, Poly1305 and ChaCha20-Poly1305 (RFC 8439's
/// vectors) run against crates/chachapoly, the assembly block function against the portable
/// one, and the one-pass AEAD against the piecewise one at every alignment, on random data.
pub fn check() {
    let st = unsafe {
        [
            mbedtls_chacha20_self_test(0),
            mbedtls_poly1305_self_test(0),
            mbedtls_chachapoly_self_test(0),
        ]
    };
    let mut x = 0x2468_ace1u32;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    };
    let mut blocks_bad = 0;
    for _ in 0..2000 {
        let s: [u32; 16] = core::array::from_fn(|_| rnd());
        let (mut a, mut b) = ([0u32; 16], [0u32; 16]);
        chachapoly::block(&s, &mut a);
        chachapoly::block_portable(&s, &mut b);
        blocks_bad += usize::from(a != b);
    }
    let mut poly_bad = 0;
    for i in 0..500 {
        let r: [u32; 4] =
            core::array::from_fn(|k| rnd() & if k == 0 { 0x0fff_ffff } else { 0x0fff_fffc });
        let words: alloc::vec::Vec<u32> = (0..4 * (1 + i % 8))
            .map(|_| if i % 5 == 0 { u32::MAX } else { rnd() })
            .collect();
        let h0: [u32; 5] = core::array::from_fn(|_| rnd() & 0x03ff_ffff);
        let (mut a, mut b) = (h0, h0);
        let hibit = if i % 7 == 0 { 0 } else { 1 << 24 };
        chachapoly::poly_words_fast(&mut a, &r, &words, hibit);
        chachapoly::poly_words_portable(&mut b, &r, &words, hibit);
        poly_bad += usize::from(a != b);
    }
    let mut aead_bad = 0;
    let mut cases = 0;
    let mut buf = alloc::vec![0u32; 1100];
    let mut out = alloc::vec![0u32; 1100];
    for len in [0usize, 1, 15, 16, 63, 64, 65, 127, 128, 200, 1000, 4096] {
        for m in 0..4 {
            let key: [u8; 32] = core::array::from_fn(|_| rnd() as u8);
            let nonce: [u8; 12] = core::array::from_fn(|_| rnd() as u8);
            let aad = [rnd() as u8; 5];
            let pt: alloc::vec::Vec<u8> = (0..len).map(|_| rnd() as u8).collect();
            unsafe {
                let p = (buf.as_mut_ptr() as *mut u8).add(m);
                let o = (out.as_mut_ptr() as *mut u8).add(3 - m);
                core::ptr::copy_nonoverlapping(pt.as_ptr(), p, len);
                let mut ctx: mbedtls_chachapoly_context = zeroed();
                let (mut t1, mut t2) = ([0u8; 16], [0u8; 16]);
                mbedtls_chachapoly_init(&mut ctx);
                mbedtls_chachapoly_setkey(&mut ctx, key.as_ptr());
                // in place: whole blocks in one pass; not in place: piece by piece
                mbedtls_chachapoly_encrypt_and_tag(
                    &mut ctx,
                    len,
                    nonce.as_ptr(),
                    aad.as_ptr(),
                    5,
                    p,
                    p,
                    t1.as_mut_ptr(),
                );
                mbedtls_chachapoly_encrypt_and_tag(
                    &mut ctx,
                    len,
                    nonce.as_ptr(),
                    aad.as_ptr(),
                    5,
                    pt.as_ptr(),
                    o,
                    t2.as_mut_ptr(),
                );
                let same = t1 == t2
                    && core::slice::from_raw_parts(p, len) == core::slice::from_raw_parts(o, len);
                let back = mbedtls_chachapoly_auth_decrypt(
                    &mut ctx,
                    len,
                    nonce.as_ptr(),
                    aad.as_ptr(),
                    5,
                    t1.as_ptr(),
                    p,
                    p,
                ) == 0
                    && core::slice::from_raw_parts(p, len) == &pt[..];
                mbedtls_chachapoly_free(&mut ctx);
                aead_bad += usize::from(!(same && back));
                cases += 1;
            }
        }
    }
    log::info!(
        "cbench check: MbedTLS self-tests (0 = passed) ChaCha20 {}, Poly1305 {}, ChaCha20-Poly1305 {}; assembly against the portable Rust: ChaCha20 blocks {} of 2000 differ, Poly1305 runs {} of 500; one-pass AEAD against piecewise, sealed and opened again: {} of {cases} wrong",
        st[0],
        st[1],
        st[2],
        blocks_bad,
        poly_bad,
        aead_bad
    );
}

/// `cbench N rx`: our record layer's receive path, `tlsrec::Reader` over sealed 16 kB records
/// in pieces of a TCP segment (1460 B), each record decrypted in place and its tag checked
/// (sealing is not timed); in internal RAM and in PSRAM (one record, and four in turn). Its
/// parts alone: `cbench N split` (ChaCha20, Poly1305, both in one pass, the same code).
/// Synchronous and not inlined: the bring-up image has little flash to spare.
#[inline(never)]
pub fn rx(n: usize) {
    let n = n.clamp(4, 256);
    const SLOT: usize = RECORD + 5 + 1 + TAG + 2;
    let mut int: allocator_api2::vec::Vec<u32, esp_alloc::InternalMemory> =
        allocator_api2::vec::Vec::new_in(esp_alloc::InternalMemory);
    let mut ext: allocator_api2::vec::Vec<u32, esp_alloc::ExternalMemory> =
        allocator_api2::vec::Vec::new_in(esp_alloc::ExternalMemory);
    if int.try_reserve_exact(SLOT / 4).is_err() || ext.try_reserve_exact(SLOT).is_err() {
        log::warn!("cbench: no memory for the records");
        return;
    }
    int.resize(SLOT / 4, 0);
    ext.resize(SLOT, 0);
    let (pi, pe) = (int.as_mut_ptr().cast::<u8>(), ext.as_mut_ptr().cast::<u8>());
    let four = [0, 1, 2, 3].map(|i| unsafe { pe.add(i * SLOT) });
    let places: [(&str, &[*mut u8]); 3] = [
        ("internal RAM", &[pi]),
        ("PSRAM, 1 record", &four[..1]),
        ("PSRAM, 4 in turn", &four),
    ];
    let plain = alloc::vec![0x41u8; RECORD];
    let secret = [0x42u8; 32];
    for (place, bufs) in places {
        let mut w = tlsrec::Writer::new(&secret);
        let mut rd = tlsrec::Reader::new(&secret);
        let (mut us, mut ok) = (0u64, true);
        for i in 0..n {
            // SAFETY: SLOT bytes of the buffer
            let rec = unsafe { core::slice::from_raw_parts_mut(bufs[i % bufs.len()], SLOT) };
            let len = w.seal(23, &plain, rec);
            let t = Instant::now();
            for seg in rec[..len].chunks_mut(1460) {
                let mut at = 0;
                while ok && at < seg.len() {
                    match rd.step(&mut seg[at..]) {
                        Ok((used, _)) => at += used,
                        Err(_) => ok = false,
                    }
                }
            }
            us += t.elapsed().as_micros();
        }
        // (cycles per byte at the CPU's 240 MHz, ×100)
        let cpb = us * 24_000 / (n * RECORD) as u64;
        log::info!(
            "cbench rx {place:16}: tlsrec reader, tag checked: {} kB/s, {} us per record, {}.{:02} cycles/B{}",
            kbs(n * RECORD, us),
            us / n as u64,
            cpb / 100,
            cpb % 100,
            if ok { "" } else { " (a record FAILED its tag)" }
        );
    }
}
