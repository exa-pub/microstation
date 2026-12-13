//! MbedTLS 3.6's ChaCha20, Poly1305 and ChaCha20-Poly1305 modules as C functions, for a
//! MbedTLS built with `MBEDTLS_CHACHA20_ALT`, `MBEDTLS_POLY1305_ALT` and
//! `MBEDTLS_CHACHAPOLY_ALT`. The contexts have the layout of MbedTLS's own (its `*_alt.h`
//! headers must declare exactly these structures), so code that allocates them from MbedTLS's
//! headers or from bindings made without the `_ALT` switches agrees on their size. The meaning
//! of two private fields differs: `Poly1305Ctx::acc` holds 26-bit limbs, and the keystream of
//! `Chacha20Ctx` is kept as words.
//!
//! Semantics, return values and the state machine of the AEAD follow MbedTLS's
//! `chacha20.c`, `poly1305.c` and `chachapoly.c` (3.6.5) line by line, except that
//! `mbedtls_chachapoly_update` takes the whole 64-byte blocks of an in-place call in one pass
//! (`crate::open_in_place`).
//!
//! Safety, for every function here: the pointers are what MbedTLS's documentation of the same
//! function requires (valid contexts, buffers of the given lengths, `input` and `output` either
//! the same or not overlapping); MbedTLS is the only caller.
#![allow(clippy::missing_safety_doc)]
use core::ffi::c_int;

use crate::{block, poly_blocks, poly_key, poly_last, poly_tag, whole_blocks};

const CHACHAPOLY_BAD_STATE: c_int = -0x0054;
const CHACHAPOLY_AUTH_FAILED: c_int = -0x0056;

/// `mbedtls_chacha20_context`
#[repr(C)]
pub struct Chacha20Ctx {
    state: [u32; 16],
    keystream: [u32; 16],
    keystream_bytes_used: usize,
}

/// `mbedtls_poly1305_context`
#[repr(C)]
pub struct Poly1305Ctx {
    r: [u32; 4],
    s: [u32; 4],
    acc: [u32; 5],
    queue: [u8; 16],
    queue_len: usize,
}

/// `mbedtls_chachapoly_context`
#[repr(C)]
pub struct ChachaPolyCtx {
    chacha20: Chacha20Ctx,
    poly1305: Poly1305Ctx,
    aad_len: u64,
    ciphertext_len: u64,
    state: c_int,
    /// `MBEDTLS_CHACHAPOLY_ENCRYPT` 0, `MBEDTLS_CHACHAPOLY_DECRYPT` 1
    mode: c_int,
}

const ENCRYPT: c_int = 0;
const ST_INIT: c_int = 0;
const ST_AAD: c_int = 1;
const ST_CIPHERTEXT: c_int = 2;
const ST_FINISHED: c_int = 3;

/// Clears memory so that the compiler cannot drop the stores (a `memset` it must assume is
/// looked at afterwards).
fn zeroize<T>(v: &mut T) {
    // SAFETY: inside `v`; all-zero bytes are a valid value of every type cleared here
    unsafe { core::ptr::write_bytes(v as *mut T as *mut u8, 0, core::mem::size_of::<T>()) };
    core::hint::black_box(v);
}

/// # Safety
/// `p` valid for `len` bytes (or `len` 0).
unsafe fn slice<'a>(p: *const u8, len: usize) -> &'a [u8] {
    if len == 0 {
        &[]
    } else {
        // SAFETY: the caller's
        unsafe { core::slice::from_raw_parts(p, len) }
    }
}

// ---- ChaCha20

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_chacha20_init(ctx: *mut Chacha20Ctx) {
    // SAFETY: a valid context
    let ctx = unsafe { &mut *ctx };
    zeroize(ctx);
    ctx.keystream_bytes_used = 64;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_chacha20_free(ctx: *mut Chacha20Ctx) {
    if !ctx.is_null() {
        // SAFETY: a valid context
        zeroize(unsafe { &mut *ctx });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_chacha20_setkey(ctx: *mut Chacha20Ctx, key: *const u8) -> c_int {
    // SAFETY: a valid context and a 32-byte key
    let (ctx, key) = unsafe { (&mut *ctx, &*(key as *const [u8; 32])) };
    let st = crate::state(key, 0, &[0; 12]);
    ctx.state[..12].copy_from_slice(&st[..12]);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_chacha20_starts(
    ctx: *mut Chacha20Ctx,
    nonce: *const u8,
    counter: u32,
) -> c_int {
    // SAFETY: a valid context and a 12-byte nonce
    let (ctx, nonce) = unsafe { (&mut *ctx, &*(nonce as *const [u8; 12])) };
    let st = crate::state(&[0; 32], counter, nonce);
    ctx.state[12..].copy_from_slice(&st[12..]);
    zeroize(&mut ctx.keystream);
    ctx.keystream_bytes_used = 64;
    0
}

impl Chacha20Ctx {
    fn ks_byte(&self, i: usize) -> u8 {
        (self.keystream[i / 4] >> (8 * (i % 4))) as u8
    }

    /// `mbedtls_chacha20_update`: the leftover keystream first, then whole blocks, then a
    /// partial one whose rest is kept.
    unsafe fn update(&mut self, len: usize, input: *const u8, output: *mut u8) {
        let mut off = 0;
        // SAFETY (all pointer accesses): inside the caller's buffers of `len` bytes
        unsafe {
            while off < len && self.keystream_bytes_used < 64 {
                *output.add(off) = *input.add(off) ^ self.ks_byte(self.keystream_bytes_used);
                self.keystream_bytes_used += 1;
                off += 1;
            }
            while len - off >= 64 {
                block(&self.state, &mut self.keystream);
                self.state[12] = self.state[12].wrapping_add(1);
                let (i, o) = (input.add(off), output.add(off));
                if (i as usize | o as usize) & 3 == 0 {
                    for (j, k) in self.keystream.iter().enumerate() {
                        let x = (i as *const u32).add(j).read() ^ k;
                        (o as *mut u32).add(j).write(x);
                    }
                } else {
                    for j in 0..64 {
                        *o.add(j) = *i.add(j) ^ self.ks_byte(j);
                    }
                }
                off += 64;
            }
            if off < len {
                block(&self.state, &mut self.keystream);
                self.state[12] = self.state[12].wrapping_add(1);
                let n = len - off;
                for j in 0..n {
                    *output.add(off + j) = *input.add(off + j) ^ self.ks_byte(j);
                }
                self.keystream_bytes_used = n;
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_chacha20_update(
    ctx: *mut Chacha20Ctx,
    size: usize,
    input: *const u8,
    output: *mut u8,
) -> c_int {
    // SAFETY: the caller's
    unsafe { (*ctx).update(size, input, output) };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_chacha20_crypt(
    key: *const u8,
    nonce: *const u8,
    counter: u32,
    size: usize,
    input: *const u8,
    output: *mut u8,
) -> c_int {
    // SAFETY: an all-zero context is a valid one
    let mut ctx: Chacha20Ctx = unsafe { core::mem::zeroed() };
    // SAFETY: the caller's
    unsafe {
        mbedtls_chacha20_init(&mut ctx);
        mbedtls_chacha20_setkey(&mut ctx, key);
        mbedtls_chacha20_starts(&mut ctx, nonce, counter);
        ctx.update(size, input, output);
    }
    zeroize(&mut ctx);
    0
}

// ---- Poly1305

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_poly1305_init(ctx: *mut Poly1305Ctx) {
    // SAFETY: a valid context
    zeroize(unsafe { &mut *ctx });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_poly1305_free(ctx: *mut Poly1305Ctx) {
    if !ctx.is_null() {
        // SAFETY: a valid context
        zeroize(unsafe { &mut *ctx });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_poly1305_starts(ctx: *mut Poly1305Ctx, key: *const u8) -> c_int {
    // SAFETY: a valid context and a 32-byte key
    let (ctx, key) = unsafe { (&mut *ctx, slice(key, 32)) };
    (ctx.r, ctx.s) = poly_key(key);
    ctx.acc = [0; 5];
    zeroize(&mut ctx.queue);
    ctx.queue_len = 0;
    0
}

impl Poly1305Ctx {
    fn update(&mut self, mut data: &[u8]) {
        if self.queue_len > 0 {
            let n = (16 - self.queue_len).min(data.len());
            self.queue[self.queue_len..self.queue_len + n].copy_from_slice(&data[..n]);
            self.queue_len += n;
            data = &data[n..];
            if self.queue_len == 16 {
                let q = self.queue;
                poly_blocks(&self.r, &mut self.acc, &q);
                self.queue_len = 0;
            }
        }
        let whole = data.len() & !15;
        poly_blocks(&self.r, &mut self.acc, &data[..whole]);
        let rest = &data[whole..];
        self.queue[..rest.len()].copy_from_slice(rest);
        self.queue_len += rest.len();
    }

    fn finish(&mut self) -> [u8; 16] {
        if self.queue_len > 0 {
            let q = self.queue;
            poly_last(&self.r, &mut self.acc, &q[..self.queue_len]);
            self.queue_len = 0;
        }
        poly_tag(&self.acc, &self.s)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_poly1305_update(
    ctx: *mut Poly1305Ctx,
    input: *const u8,
    ilen: usize,
) -> c_int {
    // SAFETY: the caller's
    unsafe { (*ctx).update(slice(input, ilen)) };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_poly1305_finish(ctx: *mut Poly1305Ctx, mac: *mut u8) -> c_int {
    // SAFETY: the caller's
    unsafe { *(mac as *mut [u8; 16]) = (*ctx).finish() };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_poly1305_mac(
    key: *const u8,
    input: *const u8,
    ilen: usize,
    mac: *mut u8,
) -> c_int {
    // SAFETY: an all-zero context is a valid one
    let mut ctx: Poly1305Ctx = unsafe { core::mem::zeroed() };
    // SAFETY: the caller's
    unsafe {
        mbedtls_poly1305_starts(&mut ctx, key);
        ctx.update(slice(input, ilen));
        *(mac as *mut [u8; 16]) = ctx.finish();
    }
    zeroize(&mut ctx);
    0
}

// ---- ChaCha20-Poly1305

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_chachapoly_init(ctx: *mut ChachaPolyCtx) {
    // SAFETY: a valid context
    let ctx = unsafe { &mut *ctx };
    // SAFETY: its own fields
    unsafe {
        mbedtls_chacha20_init(&mut ctx.chacha20);
        mbedtls_poly1305_init(&mut ctx.poly1305);
    }
    ctx.aad_len = 0;
    ctx.ciphertext_len = 0;
    ctx.state = ST_INIT;
    ctx.mode = ENCRYPT;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_chachapoly_free(ctx: *mut ChachaPolyCtx) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: a valid context
    let ctx = unsafe { &mut *ctx };
    // SAFETY: its own fields
    unsafe {
        mbedtls_chacha20_free(&mut ctx.chacha20);
        mbedtls_poly1305_free(&mut ctx.poly1305);
    }
    ctx.aad_len = 0;
    ctx.ciphertext_len = 0;
    ctx.state = ST_INIT;
    ctx.mode = ENCRYPT;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_chachapoly_setkey(
    ctx: *mut ChachaPolyCtx,
    key: *const u8,
) -> c_int {
    // SAFETY: the caller's
    unsafe { mbedtls_chacha20_setkey(&mut (*ctx).chacha20, key) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_chachapoly_starts(
    ctx: *mut ChachaPolyCtx,
    nonce: *const u8,
    mode: c_int,
) -> c_int {
    // SAFETY: a valid context
    let ctx = unsafe { &mut *ctx };
    // the one-time key: the first half of block 0; the message starts at block 1
    // SAFETY: the caller's nonce
    unsafe { mbedtls_chacha20_starts(&mut ctx.chacha20, nonce, 0) };
    let mut ks = [0u32; 16];
    block(&ctx.chacha20.state, &mut ks);
    ctx.chacha20.state[12] = 1;
    let mut key = [0u8; 32];
    for i in 0..8 {
        key[4 * i..4 * i + 4].copy_from_slice(&ks[i].to_le_bytes());
    }
    // SAFETY: a 32-byte key
    unsafe { mbedtls_poly1305_starts(&mut ctx.poly1305, key.as_ptr()) };
    zeroize(&mut key);
    zeroize(&mut ks);
    ctx.aad_len = 0;
    ctx.ciphertext_len = 0;
    ctx.state = ST_AAD;
    ctx.mode = mode;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_chachapoly_update_aad(
    ctx: *mut ChachaPolyCtx,
    aad: *const u8,
    aad_len: usize,
) -> c_int {
    // SAFETY: a valid context
    let ctx = unsafe { &mut *ctx };
    if ctx.state != ST_AAD {
        return CHACHAPOLY_BAD_STATE;
    }
    ctx.aad_len += aad_len as u64;
    // SAFETY: the caller's
    ctx.poly1305.update(unsafe { slice(aad, aad_len) });
    0
}

/// Zeros up to the next 16-byte boundary of what Poly1305 has taken.
fn pad16(poly: &mut Poly1305Ctx, len: u64) {
    let part = (len % 16) as usize;
    if part != 0 {
        poly.update(&[0u8; 15][..16 - part]);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_chachapoly_update(
    ctx: *mut ChachaPolyCtx,
    len: usize,
    input: *const u8,
    output: *mut u8,
) -> c_int {
    // SAFETY: a valid context
    let ctx = unsafe { &mut *ctx };
    if ctx.state != ST_AAD && ctx.state != ST_CIPHERTEXT {
        return CHACHAPOLY_BAD_STATE;
    }
    if ctx.state == ST_AAD {
        ctx.state = ST_CIPHERTEXT;
        pad16(&mut ctx.poly1305, ctx.aad_len);
    }
    ctx.ciphertext_len += len as u64;
    let mut done = 0;
    // in place, on a block boundary of both: whole blocks in one pass
    if core::ptr::eq(input, output)
        && ctx.chacha20.keystream_bytes_used == 64
        && ctx.poly1305.queue_len == 0
    {
        let n = whole_blocks(output as usize, len);
        if n > 0 {
            let p = &mut ctx.poly1305;
            // SAFETY: n whole blocks of the caller's buffer, as `whole_blocks` allows
            unsafe {
                if ctx.mode == ENCRYPT {
                    crate::seal_in_place(&mut ctx.chacha20.state, &p.r, &mut p.acc, output, n)
                } else {
                    crate::open_in_place(&mut ctx.chacha20.state, &p.r, &mut p.acc, output, n)
                }
            }
            done = 64 * n;
        }
    }
    let rest = len - done;
    if rest > 0 {
        // SAFETY: the caller's buffers, from `done` on
        unsafe {
            let (i, o) = (input.add(done), output.add(done));
            if ctx.mode == ENCRYPT {
                ctx.chacha20.update(rest, i, o);
                ctx.poly1305.update(slice(o, rest));
            } else {
                ctx.poly1305.update(slice(i, rest));
                ctx.chacha20.update(rest, i, o);
            }
        }
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mbedtls_chachapoly_finish(ctx: *mut ChachaPolyCtx, mac: *mut u8) -> c_int {
    // SAFETY: a valid context
    let ctx = unsafe { &mut *ctx };
    match ctx.state {
        ST_INIT => return CHACHAPOLY_BAD_STATE,
        ST_AAD => pad16(&mut ctx.poly1305, ctx.aad_len),
        ST_CIPHERTEXT => pad16(&mut ctx.poly1305, ctx.ciphertext_len),
        _ => {}
    }
    ctx.state = ST_FINISHED;
    let mut lens = [0u8; 16];
    lens[..8].copy_from_slice(&ctx.aad_len.to_le_bytes());
    lens[8..].copy_from_slice(&ctx.ciphertext_len.to_le_bytes());
    ctx.poly1305.update(&lens);
    // SAFETY: a 16-byte tag
    unsafe { *(mac as *mut [u8; 16]) = ctx.poly1305.finish() };
    0
}

#[allow(clippy::too_many_arguments)]
unsafe fn crypt_and_tag(
    ctx: *mut ChachaPolyCtx,
    mode: c_int,
    length: usize,
    nonce: *const u8,
    aad: *const u8,
    aad_len: usize,
    input: *const u8,
    output: *mut u8,
    tag: *mut u8,
) -> c_int {
    // SAFETY: the caller's
    unsafe {
        let mut r = mbedtls_chachapoly_starts(ctx, nonce, mode);
        if r == 0 {
            r = mbedtls_chachapoly_update_aad(ctx, aad, aad_len);
        }
        if r == 0 {
            r = mbedtls_chachapoly_update(ctx, length, input, output);
        }
        if r == 0 {
            r = mbedtls_chachapoly_finish(ctx, tag);
        }
        r
    }
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn mbedtls_chachapoly_encrypt_and_tag(
    ctx: *mut ChachaPolyCtx,
    length: usize,
    nonce: *const u8,
    aad: *const u8,
    aad_len: usize,
    input: *const u8,
    output: *mut u8,
    tag: *mut u8,
) -> c_int {
    // SAFETY: the caller's
    unsafe {
        crypt_and_tag(
            ctx, ENCRYPT, length, nonce, aad, aad_len, input, output, tag,
        )
    }
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn mbedtls_chachapoly_auth_decrypt(
    ctx: *mut ChachaPolyCtx,
    length: usize,
    nonce: *const u8,
    aad: *const u8,
    aad_len: usize,
    tag: *const u8,
    input: *const u8,
    output: *mut u8,
) -> c_int {
    let mut check = [0u8; 16];
    // SAFETY: the caller's
    let r = unsafe {
        crypt_and_tag(
            ctx,
            1,
            length,
            nonce,
            aad,
            aad_len,
            input,
            output,
            check.as_mut_ptr(),
        )
    };
    if r != 0 {
        return r;
    }
    // constant time: every byte compared
    let mut diff = 0u8;
    for (i, c) in check.iter().enumerate() {
        // SAFETY: a 16-byte tag
        diff |= c ^ unsafe { core::ptr::read_volatile(tag.add(i)) };
    }
    if core::hint::black_box(diff) != 0 {
        for i in 0..length {
            // SAFETY: the output buffer
            unsafe { output.add(i).write_volatile(0) };
        }
        return CHACHAPOLY_AUTH_FAILED;
    }
    0
}
