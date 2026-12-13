//! The TLS 1.3 session tickets kept for resumption (`net.rs` says how they are used): in
//! PSRAM, per host and port (`tlsrec::ticket::Store`: the newest two per host, eight in all,
//! each used once and not after its lifetime). Lost at a restart. Network core only.
use alloc::{boxed::Box, ffi::CString};
use core::{cell::RefCell, ffi::c_int};

use critical_section::Mutex;
use mbedtls_rs::{SavedSession, sys};
use tlsrec::ticket::{MAX_HOST, Store};

/// Allocated with the first ticket (~5 kB, PSRAM).
static STORE: Mutex<RefCell<Option<Box<Store>>>> = Mutex::new(RefCell::new(None));

/// The key exchanges a kept ticket may be offered with (the handshake's configuration picks:
/// `net::KEX_MODES`).
const TICKET_KEX: u8 = (sys::MBEDTLS_SSL_TLS1_3_TICKET_ALLOW_PSK_RESUMPTION
    | sys::MBEDTLS_SSL_TLS1_3_TICKET_ALLOW_PSK_EPHEMERAL_RESUMPTION) as u8;

/// On the clock of `mbedtls_ms_time` (`tlsclock::Uptime`).
fn now_ms() -> u64 {
    embassy_time::Instant::now().as_millis()
}

/// Where a connection's tickets go: its host and port, its cipher suite, and the resumption
/// master secret the tickets' PSKs derive from (zeroed when the connection goes).
pub struct From {
    host: [u8; MAX_HOST],
    len: u8,
    port: u16,
    suite: u16,
    rms: tlsrec::Secret,
}

impl From {
    /// `None` for a host name too long to keep tickets for, or not a SHA-256 suite's secret.
    pub fn new(host: &str, port: u16, suite: c_int, rms: &[u8]) -> Option<Self> {
        if host.is_empty() || host.len() > MAX_HOST || rms.len() != 32 {
            return None;
        }
        let mut me = Self {
            host: [0; MAX_HOST],
            len: host.len() as u8,
            port,
            suite: u16::try_from(suite).ok()?,
            rms: [0; 32],
        };
        me.host[..host.len()].copy_from_slice(host.as_bytes());
        me.rms.copy_from_slice(rms);
        Some(me)
    }

    fn host(&self) -> &str {
        core::str::from_utf8(&self.host[..usize::from(self.len)]).unwrap_or("")
    }

    /// Keeps the tickets the reader has just handed up (`tlsrec::Out::Tickets`), if any.
    pub fn keep(&self, rec: &tlsrec::Reader) {
        let mut psks = [[0u8; 32]; tlsrec::MAX_TICKETS];
        let mut n = 0;
        for (t, psk) in rec.tickets().zip(psks.iter_mut()) {
            *psk = t.psk(&self.rms);
            n += 1;
        }
        if n == 0 {
            return;
        }
        if critical_section::with(|cs| STORE.borrow_ref(cs).is_none()) {
            // SAFETY: all zeros is an empty store (`tlsrec::ticket::Store`); 5 kB: PSRAM
            let fresh = unsafe { Box::<Store>::new_zeroed().assume_init() };
            critical_section::with(|cs| {
                STORE.borrow_ref_mut(cs).get_or_insert(fresh);
            });
        }
        let now = now_ms();
        let kept = critical_section::with(|cs| {
            let mut st = STORE.borrow_ref_mut(cs);
            let st = st.as_mut().expect("allocated above");
            rec.tickets()
                .zip(psks.iter())
                .filter(|(t, psk)| st.put(self.host(), self.port, self.suite, t, psk, now))
                .count()
        });
        psks.fill([0; 32]);
        #[cfg(feature = "bringup")]
        log::info!("tls: {}: {kept} of {n} session tickets kept", self.host());
        let _ = kept;
    }
}

impl Drop for From {
    fn drop(&mut self) {
        // SAFETY: a field of ours; volatile so that the zeroing is not left out
        unsafe { core::ptr::write_volatile(&mut self.rms, [0; 32]) };
    }
}

/// Bring-up: the next ticket offered has a wrong PSK (`tlsresume bad`: the server refuses the
/// handshake, which is then made again in full).
#[cfg(feature = "bringup")]
pub static BAD_PSK: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The newest valid ticket for `host:port`, taken from the store, as a session MbedTLS offers.
pub fn offer(host: &str, port: u16) -> Option<SavedSession> {
    let name = CString::new(host).ok()?;
    let now = now_ms();
    critical_section::with(|cs| {
        let mut st = STORE.borrow_ref_mut(cs);
        st.as_mut()?.take(host, port, now, |e| {
            let mut psk = *e.psk();
            #[cfg(feature = "bringup")]
            if BAD_PSK.swap(false, core::sync::atomic::Ordering::Relaxed) {
                psk[0] ^= 1;
            }
            let s = SavedSession::tls13_ticket(
                &name,
                c_int::from(e.suite),
                e.ticket(),
                e.lifetime,
                e.age_add,
                e.received_ms as sys::mbedtls_ms_time_t,
                &psk,
                TICKET_KEX,
            );
            // SAFETY: a local; volatile so that the zeroing is not left out
            unsafe { core::ptr::write_volatile(&mut psk, [0; 32]) };
            s
        })
    })?
    .ok()
}

/// Forgets the tickets of `host:port` (a resumption with one failed).
pub fn forget(host: &str, port: u16) {
    critical_section::with(|cs| {
        if let Some(st) = STORE.borrow_ref_mut(cs).as_mut() {
            st.forget(host, port);
        }
    });
}
