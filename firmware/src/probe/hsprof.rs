//! Where a TLS handshake's time goes. Every read and write MbedTLS makes on the socket
//! during the handshake is recorded with the handshake's state at that moment, the time it
//! ended and how long it waited for the network; the certificate chain's verification is
//! marked by a callback that only looks (`mbedtls_ssl_set_verify`; it changes no flag, so the
//! verification's result is MbedTLS's own). One log line per handshake (`tlsprof:`):
//!
//! ```text
//! tlsprof: HOST: N ms, waited W ms, group G, resumed R: <ev> <ev> …
//! ev = <kind><state>:<bytes>@<end, ms>[w<waited, ms>]   kind r = read, w = write
//!    | v<depth>:<pk type>-<bits>/<sig pk>-<sig md>@<ms>   (the chain's verification callback)
//! ```
//!
//! The state numbers are MbedTLS 3.6's `mbedtls_ssl_states` (2 server hello, 19 encrypted
//! extensions, 3 server certificate, 9 certificate verify, 13 server finished, 11 client
//! finished, 22 client CCS after server finished, 15 wrap-up …).
use core::{ffi::c_void, fmt::Write as _};

use embassy_time::Instant;
use mbedtls_rs::sys;

#[derive(Clone, Copy)]
struct Ev {
    kind: u8,
    state: u8,
    n: u16,
    at_us: u32,
    wait_us: u32,
}

/// One handshake's record (lives in the connection's socket wrapper).
pub struct HsProf {
    ctx: *mut sys::mbedtls_ssl_context,
    t0: Instant,
    waited_us: u32,
    allocs0: u32,
    ev: heapless::Vec<Ev, 48>,
    /// The first plaintext handshake record (the ServerHello), for its key share.
    hello: heapless::Vec<u8, 160>,
    in_hello: bool,
}

impl Default for HsProf {
    fn default() -> Self {
        Self {
            ctx: core::ptr::null_mut(),
            t0: Instant::now(),
            waited_us: 0,
            allocs0: crate::mem::C_ALLOCS.load(core::sync::atomic::Ordering::Relaxed),
            ev: heapless::Vec::new(),
            hello: heapless::Vec::new(),
            in_hello: false,
        }
    }
}

impl HsProf {
    /// Starts recording for the handshake on `ctx` (which stays where it is until `report`).
    pub fn start(&mut self, ctx: *mut sys::mbedtls_ssl_context) {
        *self = Self {
            ctx,
            ..Self::default()
        };
        // SAFETY: `ctx` is the session's context, alive for the handshake; `self` lives in the
        // boxed connection's socket wrapper and does not move before `stop`.
        unsafe {
            sys::mbedtls_ssl_set_verify(ctx, Some(on_verify), self as *mut Self as *mut c_void)
        };
    }

    fn state(&self) -> u8 {
        if self.ctx.is_null() {
            return 0xff;
        }
        // SAFETY: as in `start`
        unsafe { (*self.ctx).private_state as u8 }
    }

    pub fn active(&self) -> bool {
        !self.ctx.is_null()
    }

    /// A socket operation that began at `began` (and its state then) has ended.
    pub fn io(&mut self, write: bool, state: u8, began: Instant, n: usize) {
        if !self.active() {
            return;
        }
        let now = Instant::now();
        let wait = (now - began).as_micros() as u32;
        if !write {
            self.waited_us += wait;
        }
        let _ = self.ev.push(Ev {
            kind: if write { b'w' } else { b'r' },
            state,
            n: n.min(65535) as u16,
            at_us: (now - self.t0).as_micros() as u32,
            wait_us: wait,
        });
    }

    pub fn now_state(&self) -> u8 {
        self.state()
    }

    /// Bytes read in the clear: the first handshake record (type 22) is the ServerHello.
    pub fn sniff(&mut self, rec_type: u8, body: &[u8], first_of_record: bool) {
        if !self.active() {
            return;
        }
        if first_of_record {
            self.in_hello = rec_type == 22 && self.hello.is_empty();
        }
        if self.in_hello {
            let room = self.hello.capacity() - self.hello.len();
            let _ = self.hello.extend_from_slice(&body[..body.len().min(room)]);
        }
    }

    /// The key-share group of the ServerHello (`None`: not seen), and whether it was a
    /// HelloRetryRequest.
    fn group(&self) -> Option<(u16, bool)> {
        let h = &self.hello[..];
        // handshake header 4, version 2, random 32
        if h.len() < 40 || h[0] != 2 {
            return None;
        }
        const HRR: [u8; 4] = [0xcf, 0x21, 0xad, 0x74];
        let hrr = h[6..10] == HRR;
        let mut p = 38;
        let sid = *h.get(p)? as usize;
        p += 1 + sid + 2 + 1;
        let ext_len = u16::from_be_bytes([*h.get(p)?, *h.get(p + 1)?]) as usize;
        p += 2;
        let end = (p + ext_len).min(h.len());
        while p + 4 <= end {
            let t = u16::from_be_bytes([h[p], h[p + 1]]);
            let l = u16::from_be_bytes([h[p + 2], h[p + 3]]) as usize;
            if t == 0x0033 && p + 6 <= h.len() {
                return Some((u16::from_be_bytes([h[p + 4], h[p + 5]]), hrr));
            }
            p += 4 + l;
        }
        None
    }

    /// Ends the recording and logs it.
    pub fn report(&mut self, host: &str, ok: bool) {
        if !self.active() {
            return;
        }
        // SAFETY: as in `start`
        unsafe { sys::mbedtls_ssl_set_verify(self.ctx, None, core::ptr::null_mut()) };
        self.ctx = core::ptr::null_mut();
        let total = self.t0.elapsed().as_micros() as u32;
        let mut line = heapless::String::<1024>::new();
        let ms = |us: u32| (us + 500) / 1000;
        let (group, hrr) = match self.group() {
            Some((g, h)) => (g, h),
            None => (0, false),
        };
        let _ = write!(
            line,
            "tlsprof: {host}: {} ms, waited {} ms, {} C allocations, group {group:#06x}{}{}:",
            ms(total),
            ms(self.waited_us),
            crate::mem::C_ALLOCS
                .load(core::sync::atomic::Ordering::Relaxed)
                .wrapping_sub(self.allocs0),
            if hrr { " (retry)" } else { "" },
            if ok { "" } else { ", FAILED" }
        );
        for e in &self.ev {
            let _ = match e.kind {
                b'v' => write!(
                    line,
                    " v{}:{}-{}/{}-{}@{}",
                    e.state,
                    e.wait_us >> 16,
                    e.n,
                    (e.wait_us >> 8) & 0xff,
                    e.wait_us & 0xff,
                    ms(e.at_us)
                ),
                k => write!(
                    line,
                    " {}{}:{}@{}w{}",
                    k as char,
                    e.state,
                    e.n,
                    ms(e.at_us),
                    ms(e.wait_us)
                ),
            };
        }
        log::info!("{line}");
    }
}

/// The verification callback: records the time, the certificate's depth, its key and how it
/// was signed. Leaves `flags` alone and returns 0: the result is MbedTLS's.
unsafe extern "C" fn on_verify(
    p: *mut c_void,
    crt: *mut sys::mbedtls_x509_crt,
    depth: core::ffi::c_int,
    _flags: *mut u32,
) -> core::ffi::c_int {
    // SAFETY: `p` is the `HsProf` of `start`; `crt` is MbedTLS's certificate for the call
    let (prof, crt) = unsafe { (&mut *(p as *mut HsProf), &*crt) };
    let (pk, bits) = unsafe {
        (
            sys::mbedtls_pk_get_type(&crt.pk) as u16,
            sys::mbedtls_pk_get_bitlen(&crt.pk) as u16,
        )
    };
    let at = (Instant::now() - prof.t0).as_micros() as u32;
    let _ = prof.ev.push(Ev {
        kind: b'v',
        state: depth as u8,
        n: bits,
        at_us: at,
        wait_us: (u32::from(pk) << 16)
            | ((crt.private_sig_pk as u32 & 0xff) << 8)
            | (crt.private_sig_md as u32 & 0xff),
    });
    0
}
