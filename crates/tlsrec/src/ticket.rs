//! Session resumption's client side, the parts outside the handshake: a NewSessionTicket
//! (RFC 8446 §4.6.1) parsed, its PSK (§4.6.1: `HKDF-Expand-Label(resumption_master_secret,
//! "resumption", ticket_nonce, 32)`), and [`Store`], the tickets kept per host and port.
//!
//! The handshake that offers a ticket is not done here (on the station: MbedTLS, given the
//! ticket, its PSK and its age). A ticket only comes from a connection whose handshake verified
//! the server's certificate for that host name; offering it again to the same host and port
//! relies on that verification, as every TLS 1.3 client's resumption does.
use crate::keys::{expand_label, Secret};

/// The longest lifetime a server may give a ticket (seconds, seven days).
pub const MAX_LIFETIME: u32 = 604_800;
/// The longest ticket kept (longer ones are not kept: real servers' are 100–300 bytes).
pub const MAX_TICKET: usize = 512;
/// The longest host name tickets are kept for.
pub const MAX_HOST: usize = 64;
/// Tickets kept in all.
pub const SLOTS: usize = 8;
/// Tickets kept per host and port (the newest).
pub const PER_HOST: usize = 2;
/// A ticket is not offered in the last seconds of its lifetime (the server counts its age too).
pub const MARGIN_MS: u64 = 10_000;

const EXT_EARLY_DATA: u16 = 42;

/// A NewSessionTicket's body (after the 4-byte handshake header).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket<'a> {
    /// Seconds the ticket may be used for (0: not to be used).
    pub lifetime: u32,
    pub age_add: u32,
    pub nonce: &'a [u8],
    pub ticket: &'a [u8],
    /// The early_data extension's max_early_data_size, if any (this client sends no early data).
    pub max_early_data: Option<u32>,
}

impl<'a> Ticket<'a> {
    /// `None` for a malformed message, or a lifetime over seven days (RFC 8446: "MUST NOT").
    pub fn parse(b: &'a [u8]) -> Option<Self> {
        let mut r = b;
        let mut take = |n: usize| -> Option<&'a [u8]> {
            if r.len() < n {
                return None;
            }
            let (h, t) = r.split_at(n);
            r = t;
            Some(h)
        };
        let u32_ = |s: &[u8]| u32::from_be_bytes([s[0], s[1], s[2], s[3]]);
        let lifetime = u32_(take(4)?);
        let age_add = u32_(take(4)?);
        let n = usize::from(take(1)?[0]);
        let nonce = take(n)?;
        let t = take(2)?;
        let n = usize::from(u16::from_be_bytes([t[0], t[1]]));
        let ticket = take(n)?;
        let t = take(2)?;
        let n = usize::from(u16::from_be_bytes([t[0], t[1]]));
        let mut ext = take(n)?;
        if !r.is_empty() || ticket.is_empty() || lifetime > MAX_LIFETIME {
            return None;
        }
        let mut max_early_data = None;
        while !ext.is_empty() {
            if ext.len() < 4 {
                return None;
            }
            let ty = u16::from_be_bytes([ext[0], ext[1]]);
            let n = usize::from(u16::from_be_bytes([ext[2], ext[3]]));
            if ext.len() < 4 + n {
                return None;
            }
            let data = &ext[4..4 + n];
            if ty == EXT_EARLY_DATA {
                if n != 4 {
                    return None;
                }
                max_early_data = Some(u32_(data));
            }
            ext = &ext[4 + n..];
        }
        Some(Self {
            lifetime,
            age_add,
            nonce,
            ticket,
            max_early_data,
        })
    }

    /// The PSK this ticket stands for, from the connection's resumption master secret
    /// (SHA-256 suites).
    pub fn psk(&self, resumption_master_secret: &Secret) -> Secret {
        let mut k = [0u8; 32];
        expand_label(resumption_master_secret, b"resumption", self.nonce, &mut k);
        k
    }
}

/// A kept ticket.
#[derive(Clone, Copy)]
pub struct Entry {
    /// Order of arrival, from 1; 0: the slot is empty.
    seq: u32,
    host: [u8; MAX_HOST],
    host_len: u8,
    port: u16,
    /// The cipher suite of the connection it came from (it must be offered again).
    pub suite: u16,
    ticket: [u8; MAX_TICKET],
    ticket_len: u16,
    psk: Secret,
    pub age_add: u32,
    /// Seconds.
    pub lifetime: u32,
    /// When it arrived (the caller's clock, ms).
    pub received_ms: u64,
}

impl Entry {
    pub fn host(&self) -> &[u8] {
        &self.host[..usize::from(self.host_len)]
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn ticket(&self) -> &[u8] {
        &self.ticket[..usize::from(self.ticket_len)]
    }

    pub fn psk(&self) -> &Secret {
        &self.psk
    }

    fn is(&self, host: &str, port: u16) -> bool {
        self.seq != 0 && self.port == port && self.host() == host.as_bytes()
    }

    fn expired(&self, now_ms: u64) -> bool {
        now_ms < self.received_ms
            || now_ms + MARGIN_MS >= self.received_ms + u64::from(self.lifetime) * 1000
    }
}

/// Tickets per host and port: at most [`PER_HOST`] each (the newest), [`SLOTS`] in all (the
/// oldest goes). A ticket is used once ([`Store::take`] removes it; RFC 8446 §C.4: a client
/// should not reuse one) and never after its lifetime. All zeros is an empty store (so it can
/// be allocated zeroed where it is to live, ~5 kB).
pub struct Store {
    slots: [Entry; SLOTS],
    seq: u32,
}

impl Default for Store {
    fn default() -> Self {
        Self::new()
    }
}

impl Store {
    pub const fn new() -> Self {
        const EMPTY: Entry = Entry {
            seq: 0,
            host: [0; MAX_HOST],
            host_len: 0,
            port: 0,
            suite: 0,
            ticket: [0; MAX_TICKET],
            ticket_len: 0,
            psk: [0; 32],
            age_add: 0,
            lifetime: 0,
            received_ms: 0,
        };
        Self {
            slots: [EMPTY; SLOTS],
            seq: 0,
        }
    }

    fn drop_expired(&mut self, now_ms: u64) {
        for e in &mut self.slots {
            if e.seq != 0 && e.expired(now_ms) {
                e.seq = 0;
            }
        }
    }

    /// Keeps a ticket that arrived at `now_ms` on a connection to `host:port` with cipher suite
    /// `suite`; `psk` from [`Ticket::psk`]. `false`: not kept (lifetime 0, too long a ticket or
    /// host name).
    pub fn put(
        &mut self,
        host: &str,
        port: u16,
        suite: u16,
        t: &Ticket<'_>,
        psk: &Secret,
        now_ms: u64,
    ) -> bool {
        if t.lifetime == 0
            || t.ticket.is_empty()
            || t.ticket.len() > MAX_TICKET
            || host.is_empty()
            || host.len() > MAX_HOST
        {
            return false;
        }
        self.drop_expired(now_ms);
        let oldest = |it: &mut dyn Iterator<Item = (usize, &Entry)>| {
            it.min_by_key(|(_, e)| e.seq).map(|(i, _)| i)
        };
        let mine = self.slots.iter().filter(|e| e.is(host, port)).count();
        let i = if mine >= PER_HOST {
            oldest(
                &mut self
                    .slots
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e.is(host, port)),
            )
        } else {
            // an empty slot (seq 0) is the "oldest"
            oldest(&mut self.slots.iter().enumerate())
        }
        .expect("SLOTS > 0");
        self.seq = self.seq.wrapping_add(1).max(1);
        let e = &mut self.slots[i];
        e.seq = self.seq;
        e.host[..host.len()].copy_from_slice(host.as_bytes());
        e.host_len = host.len() as u8;
        e.port = port;
        e.suite = suite;
        e.ticket[..t.ticket.len()].copy_from_slice(t.ticket);
        e.ticket_len = t.ticket.len() as u16;
        e.psk = *psk;
        e.age_add = t.age_add;
        e.lifetime = t.lifetime;
        e.received_ms = now_ms;
        true
    }

    /// The newest ticket for `host:port` that is still valid at `now_ms`, given to `f` and
    /// removed from the store.
    pub fn take<R>(
        &mut self,
        host: &str,
        port: u16,
        now_ms: u64,
        f: impl FnOnce(&Entry) -> R,
    ) -> Option<R> {
        self.drop_expired(now_ms);
        let e = self
            .slots
            .iter_mut()
            .filter(|e| e.is(host, port))
            .max_by_key(|e| e.seq)?;
        e.seq = 0;
        let r = f(e);
        e.psk = [0; 32];
        Some(r)
    }

    /// Removes every ticket of `host:port` (a resumption with one failed: the next connection
    /// makes a full handshake, whose tickets replace them). Returns how many there were.
    pub fn forget(&mut self, host: &str, port: u16) -> usize {
        let mut n = 0;
        for e in &mut self.slots {
            if e.is(host, port) {
                e.seq = 0;
                e.psk = [0; 32];
                n += 1;
            }
        }
        n
    }

    /// Valid tickets for `host:port` at `now_ms`.
    pub fn count(&self, host: &str, port: u16, now_ms: u64) -> usize {
        self.slots
            .iter()
            .filter(|e| e.is(host, port) && !e.expired(now_ms))
            .count()
    }
}
