//! The receiving side: records opened in place as their bytes arrive.
//!
//! Every record's data is decrypted where it lies (in the received frame) with the keystream
//! positioned by its offset in the record, and absorbed into its Poly1305 tag in the same pass
//! (RFC 8439 §2.8: the header as associated data, the ciphertext, padding, the lengths; a
//! partial 16-byte block is kept across pieces). The tag that follows is compared in constant
//! time; a mismatch is [`Error::BadRecordMac`], and the reader then fails every later step.
//!
//! **Nothing ends before its tag.** What the reader hands up before a record's tag is checked
//! can still turn out forged, so everything that ends something waits for the tag: a short
//! record is acted on only after it, and a streamed record's last data byte is held back until
//! it. A response whose last byte ends a record (an HTTP response: the server has nothing more
//! to send) therefore never looks complete before it is authenticated. [`Reader::end`] tells a
//! connection that ends inside a record ([`Error::Truncated`]) from a clean end.
//!
//! **The inner content type** of a TLS 1.3 record is its last non-zero plaintext byte, known only
//! at its end. The policy:
//!
//! * A record of at most [`SMALL`] plaintext bytes is gathered whole in the reader's own buffer
//!   (a copy) and acted on at its end by its type: application data is handed up from there;
//!   a NewSessionTicket that lies whole in the record is handed up ([`Out::Tickets`],
//!   [`Reader::tickets`]; one split across records is skipped); KeyUpdate changes the receive key after the record (and is
//!   reported, [`Reader::take_update_request`], when the peer asks for ours); an alert ends the
//!   connection (`close_notify`: [`Out::Closed`]).
//! * A longer record is **streamed**: its plaintext goes up as it is decrypted, except its last
//!   non-zero byte and the zeros after it, which are held back (they may be the content type and
//!   padding), and the byte before them (it may be the record's last data byte); they are
//!   handed up in front of the next piece (as [`Pre`]) once a non-zero byte follows. After its
//!   tag the held byte must be 23 (application data), and the byte before it goes up; anything
//!   else is a protocol error ([`Error::LongRecord`]) — after its first bytes were handed up as
//!   data. Real servers send handshake messages and alerts in short records.
use chachapoly::{block, open_in_place, poly_blocks, poly_key, poly_tag, whole_blocks};

use crate::keys::{Direction, Secret};

/// Plaintext bytes of a record that is gathered whole rather than streamed.
pub const SMALL: usize = 1024;
/// Largest ciphertext of a record (RFC 8446 §5.2: 2^14 + 256).
pub const MAX_RECORD: usize = 16384 + 256;
const TAG: usize = 16;

pub const CT_ALERT: u8 = 21;
pub const CT_HANDSHAKE: u8 = 22;
pub const CT_APPLICATION_DATA: u8 = 23;

const HS_NEW_SESSION_TICKET: u8 = 4;
const HS_KEY_UPDATE: u8 = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A record header that is not an encrypted TLS 1.3 record (outer type, version).
    Header,
    /// A record longer than the protocol allows, or too short to hold a type byte and a tag.
    Length,
    /// A record of only zeros (no content type).
    NoType,
    /// A streamed record (longer than [`SMALL`]) whose type turned out not to be application data.
    LongRecord(u8),
    /// An inner content type that is not application data, handshake or alert.
    ContentType(u8),
    /// A handshake message after the handshake that is not NewSessionTicket or KeyUpdate.
    Handshake(u8),
    /// A malformed KeyUpdate or alert.
    Malformed,
    /// The peer sent an alert other than close_notify (its description).
    Alert(u8),
    /// Read after close_notify.
    Closed,
    /// A record's tag did not match: its bytes were altered (or the keys are wrong).
    BadRecordMac,
    /// The connection ended inside a record.
    Truncated,
}

/// The alert `bad_record_mac` (RFC 8446 §6.2), sent when a received record fails its tag.
pub const ALERT_BAD_RECORD_MAC: u8 = 20;

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::Header => f.write_str("tls: bad record header"),
            Error::Length => f.write_str("tls: bad record length"),
            Error::NoType => f.write_str("tls: record without a content type"),
            Error::LongRecord(t) => write!(f, "tls: a long record of type {t}"),
            Error::ContentType(t) => write!(f, "tls: content type {t}"),
            Error::Handshake(t) => write!(f, "tls: handshake message {t} after the handshake"),
            Error::Malformed => f.write_str("tls: malformed message"),
            Error::Alert(d) => write!(f, "tls: alert {d} from the peer"),
            Error::Closed => f.write_str("tls: closed"),
            Error::BadRecordMac => {
                f.write_str("tls: bad_record_mac (a received record failed its tag check)")
            }
            Error::Truncated => f.write_str("tls: the connection ended inside a record"),
        }
    }
}

/// Bytes of a streamed record held back earlier and to be handed up before [`Out::Data`], in
/// this order: `lead`, `byte`, then `zeros` zero bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pre {
    pub lead: Option<u8>,
    pub byte: Option<u8>,
    pub zeros: usize,
}

impl Pre {
    pub fn is_empty(&self) -> bool {
        self.lead.is_none() && self.byte.is_none() && self.zeros == 0
    }

    pub fn len(&self) -> usize {
        usize::from(self.lead.is_some()) + usize::from(self.byte.is_some()) + self.zeros
    }

    /// Takes the last of the bytes off.
    fn pop(&mut self) -> Option<u8> {
        if self.zeros > 0 {
            self.zeros -= 1;
            Some(0)
        } else if self.byte.is_some() {
            self.byte.take()
        } else {
            self.lead.take()
        }
    }
}

/// What a [`Reader::step`] produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Out {
    /// All of the input was taken; nothing to hand up.
    None,
    /// Application data: `pre`, then the plaintext now at `input[at..at + len]` (decrypted in
    /// place; `len` may be 0 when only `pre` is due).
    Data { pre: Pre, at: usize, len: usize },
    /// Application data of a short record, in the reader's buffer: [`Reader::small`].
    Small(usize),
    /// The peer closed (close_notify).
    Closed,
    /// The short record that just ended held this many NewSessionTickets (each whole in it):
    /// [`Reader::tickets`] until the next step.
    Tickets(u8),
}

/// NewSessionTickets of one record that are handed up at most (more are skipped).
pub const MAX_TICKETS: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    Header,
    /// Ciphertext of the inner plaintext left (before the tag).
    Body(usize),
    /// Bytes of the tag compared so far.
    Tag(usize),
}

/// Handshake messages after the handshake, possibly across records.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hs {
    /// Bytes of a message header seen.
    Head(u8),
    /// Body bytes of an ignored message left.
    Skip(u32),
    /// The one body byte of a KeyUpdate is next.
    KeyUpdate,
}

/// ChaCha20-Poly1305 (RFC 8439 §2.8) opened as the ciphertext arrives, in pieces of any size:
/// each piece is decrypted in place and absorbed into the tag in the same pass, whole 64-byte
/// blocks through chachapoly's one-pass `open_in_place`. [`Open::tag`] then gives the tag the
/// ciphertext must have come with.
pub struct Open {
    /// ChaCha20 at the next keystream block; the rest of the current block in `ks[used..]`.
    chacha: [u32; 16],
    ks: [u8; 64],
    used: u8,
    /// Poly1305: the key (`r`, `s`), the accumulator, a partial 16-byte block.
    r: [u32; 4],
    s: [u32; 4],
    acc: [u32; 5],
    part: [u8; 16],
    part_len: u8,
    aad_len: u64,
    ct_len: u64,
}

impl Open {
    const EMPTY: Self = Self {
        chacha: [0; 16],
        ks: [0; 64],
        used: 64,
        r: [0; 4],
        s: [0; 4],
        acc: [0; 5],
        part: [0; 16],
        part_len: 0,
        aad_len: 0,
        ct_len: 0,
    };

    /// A message under `key` and `nonce`, with its associated data.
    pub fn new(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8]) -> Self {
        let mut o = Self::EMPTY;
        // the one-time Poly1305 key: keystream block 0
        let mut w = [0u32; 16];
        block(&chachapoly::state(key, 0, nonce), &mut w);
        let mut otk = [0u8; 32];
        for (i, x) in w.iter().take(8).enumerate() {
            otk[4 * i..4 * i + 4].copy_from_slice(&x.to_le_bytes());
        }
        (o.r, o.s) = poly_key(&otk);
        o.absorb(aad);
        o.pad();
        o.aad_len = aad.len() as u64;
        o.chacha = chachapoly::state(key, 1, nonce);
        o
    }

    /// The next piece of ciphertext, decrypted in place.
    pub fn open(&mut self, mut d: &mut [u8]) {
        self.ct_len += d.len() as u64;
        let used = usize::from(self.used);
        if used < 64 {
            let n = d.len().min(64 - used);
            self.absorb(&d[..n]);
            for (b, k) in d[..n].iter_mut().zip(&self.ks[used..used + n]) {
                *b ^= k;
            }
            self.used += n as u8;
            d = &mut d[n..];
        }
        // (here the keystream is at a block boundary, so the tag's partial block is empty)
        let n = whole_blocks(d.as_ptr() as usize, d.len());
        if n > 0 {
            // SAFETY: `n` whole blocks as `whole_blocks` allows for this slice
            unsafe { open_in_place(&mut self.chacha, &self.r, &mut self.acc, d.as_mut_ptr(), n) };
            d = &mut d[64 * n..];
        }
        while !d.is_empty() {
            let mut w = [0u32; 16];
            block(&self.chacha, &mut w);
            self.chacha[12] = self.chacha[12].wrapping_add(1);
            for (i, x) in w.iter().enumerate() {
                self.ks[4 * i..4 * i + 4].copy_from_slice(&x.to_le_bytes());
            }
            let n = d.len().min(64);
            self.absorb(&d[..n]);
            for (b, k) in d[..n].iter_mut().zip(&self.ks[..n]) {
                *b ^= k;
            }
            self.used = n as u8;
            d = &mut d[n..];
        }
    }

    /// The ciphertext is all in: the tag it must come with.
    pub fn tag(&mut self) -> [u8; 16] {
        self.pad();
        let mut lens = [0u8; 16];
        lens[..8].copy_from_slice(&self.aad_len.to_le_bytes());
        lens[8..].copy_from_slice(&self.ct_len.to_le_bytes());
        poly_blocks(&self.r, &mut self.acc, &lens);
        poly_tag(&self.acc, &self.s)
    }

    /// Bytes into the tag, across pieces (whole 16-byte blocks at once).
    fn absorb(&mut self, mut c: &[u8]) {
        let have = usize::from(self.part_len);
        if have > 0 {
            let k = c.len().min(16 - have);
            self.part[have..have + k].copy_from_slice(&c[..k]);
            c = &c[k..];
            if have + k < 16 {
                self.part_len = (have + k) as u8;
                return;
            }
            poly_blocks(&self.r, &mut self.acc, &self.part);
        }
        let whole = c.len() & !15;
        if whole > 0 {
            poly_blocks(&self.r, &mut self.acc, &c[..whole]);
        }
        let rest = c.len() - whole;
        self.part[..rest].copy_from_slice(&c[whole..]);
        self.part_len = rest as u8;
    }

    /// A partial block padded with zeros.
    fn pad(&mut self) {
        let have = usize::from(self.part_len);
        if have > 0 {
            self.part[have..].fill(0);
            poly_blocks(&self.r, &mut self.acc, &self.part);
            self.part_len = 0;
        }
    }
}

/// Counters.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub records: u32,
    /// Records gathered whole (application data among them).
    pub small: u32,
    pub tickets: u32,
    pub key_updates: u32,
    pub bytes: u64,
}

/// The receive side of a connection.
pub struct Reader {
    dir: Direction,
    st: St,
    hdr: [u8; 5],
    have: u8,
    /// The record is gathered in `buf` (short) rather than streamed.
    small: bool,
    len: usize,
    held: Pre,
    hs: Hs,
    hs_head: [u8; 4],
    /// A KeyUpdate in this record: the key changes after it.
    update_after: bool,
    update_requested: bool,
    closed: bool,
    /// Where the NewSessionTicket bodies of the record that just ended are in `buf`.
    tickets: [(u16, u16); MAX_TICKETS],
    n_tickets: u8,
    /// The record's ChaCha20-Poly1305, where its ciphertext stands.
    aead: Open,
    /// The tag the record must end with, and the differences seen so far.
    expect: [u8; 16],
    diff: u8,
    /// The error that ended the connection: every later step returns it.
    failed: Option<Error>,
    pub stats: Stats,
    buf: [u8; SMALL],
}

impl Reader {
    /// From the peer's `*_application_traffic_secret_0`.
    pub fn new(secret: &Secret) -> Self {
        Self {
            dir: Direction::new(secret),
            st: St::Header,
            hdr: [0; 5],
            have: 0,
            small: false,
            len: 0,
            held: Pre::default(),
            hs: Hs::Head(0),
            hs_head: [0; 4],
            update_after: false,
            update_requested: false,
            closed: false,
            tickets: [(0, 0); MAX_TICKETS],
            n_tickets: 0,
            aead: Open::EMPTY,
            expect: [0; 16],
            diff: 0,
            failed: None,
            stats: Stats::default(),
            buf: [0; SMALL],
        }
    }

    /// The NewSessionTickets of the record of the last [`Out::Tickets`], parsed (one that does
    /// not parse is left out). Valid until the next step.
    pub fn tickets(&self) -> impl Iterator<Item = crate::ticket::Ticket<'_>> {
        self.tickets[..usize::from(self.n_tickets)]
            .iter()
            .filter_map(|&(at, len)| {
                crate::ticket::Ticket::parse(&self.buf[usize::from(at)..usize::from(at + len)])
            })
    }

    /// The peer asked for a KeyUpdate of ours (once per request): the writer must send one
    /// before its next application data (RFC 8446 §4.6.3).
    pub fn take_update_request(&mut self) -> bool {
        core::mem::take(&mut self.update_requested)
    }

    /// Between records: no record is partly read.
    pub fn at_boundary(&self) -> bool {
        self.st == St::Header && self.have == 0
    }

    /// The application data of the last [`Out::Small`].
    pub fn small(&mut self, len: usize) -> &mut [u8] {
        &mut self.buf[..len]
    }

    pub fn direction(&self) -> &Direction {
        &self.dir
    }

    /// The transport has no more bytes: `Ok` between records (or after close_notify), else
    /// [`Error::Truncated`] — never a clean end in the middle of a record.
    pub fn end(&mut self) -> Result<(), Error> {
        if self.closed {
            return Ok(());
        }
        if let Some(e) = self.failed {
            return Err(e);
        }
        if self.at_boundary() {
            return Ok(());
        }
        self.failed = Some(Error::Truncated);
        Err(Error::Truncated)
    }

    /// Takes ciphertext from `input` (decrypting it in place) up to the next thing to hand
    /// up. Returns how many bytes were taken and what to hand up; call again with the rest.
    /// The plaintext of [`Out::Data`] stays valid in `input` (and that of [`Out::Small`] in the
    /// reader) until the next call.
    ///
    /// An error ends the connection: every later step returns it again.
    pub fn step(&mut self, input: &mut [u8]) -> Result<(usize, Out), Error> {
        if let Some(e) = self.failed {
            return Err(e);
        }
        let r = self.step_inner(input);
        if let Err(e) = r {
            self.failed = Some(e);
        }
        r
    }

    fn step_inner(&mut self, input: &mut [u8]) -> Result<(usize, Out), Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        self.n_tickets = 0;
        let mut i = 0;
        loop {
            match self.st {
                St::Header => {
                    while usize::from(self.have) < 5 && i < input.len() {
                        self.hdr[usize::from(self.have)] = input[i];
                        self.have += 1;
                        i += 1;
                    }
                    if self.have < 5 {
                        return Ok((i, Out::None));
                    }
                    self.have = 0;
                    self.begin()?;
                }
                St::Body(left) => {
                    if i == input.len() {
                        return Ok((i, Out::None));
                    }
                    let n = left.min(input.len() - i);
                    let at = i;
                    self.aead.open(&mut input[at..at + n]);
                    i += n;
                    self.stats.bytes += n as u64;
                    let left = left - n;
                    if left == 0 {
                        self.expect = self.aead.tag();
                        self.diff = 0;
                        self.st = St::Tag(0);
                    } else {
                        self.st = St::Body(left);
                    }
                    if self.small {
                        let off = self.len - left - n;
                        self.buf[off..off + n].copy_from_slice(&input[at..at + n]);
                        continue;
                    }
                    if let Some(out) = self.stream(&input[at..at + n], at) {
                        return Ok((i, out));
                    }
                }
                St::Tag(got) => {
                    let n = (TAG - got).min(input.len() - i);
                    for (b, e) in input[i..i + n].iter().zip(&self.expect[got..got + n]) {
                        self.diff |= b ^ e;
                    }
                    i += n;
                    if got + n < TAG {
                        self.st = St::Tag(got + n);
                        return Ok((i, Out::None));
                    }
                    if self.diff != 0 {
                        return Err(Error::BadRecordMac);
                    }
                    // authenticated: now the record may be acted on
                    self.st = St::Header;
                    self.dir.seq += 1;
                    self.stats.records += 1;
                    let out = if self.small {
                        self.record_end()?
                    } else {
                        // the held byte is the content type; zeros after it are padding; the
                        // byte before it was the record's last data byte
                        let held = core::mem::take(&mut self.held);
                        if held.byte != Some(CT_APPLICATION_DATA) {
                            return Err(Error::LongRecord(held.byte.unwrap_or(0)));
                        }
                        match held.lead {
                            Some(b) => Out::Data {
                                pre: Pre {
                                    lead: Some(b),
                                    ..Pre::default()
                                },
                                at: i,
                                len: 0,
                            },
                            None => Out::None,
                        }
                    };
                    if core::mem::take(&mut self.update_after) {
                        self.dir.update();
                        self.stats.key_updates += 1;
                    }
                    if out != Out::None {
                        return Ok((i, out));
                    }
                }
            }
        }
    }

    /// A header is complete: check it and set up the record.
    fn begin(&mut self) -> Result<(), Error> {
        let h = self.hdr;
        if h[0] != CT_APPLICATION_DATA || h[1] != 3 || h[2] != 3 {
            return Err(Error::Header);
        }
        let len = usize::from(u16::from_be_bytes([h[3], h[4]]));
        if !(TAG + 1..=MAX_RECORD).contains(&len) {
            return Err(Error::Length);
        }
        self.len = len - TAG;
        self.small = self.len <= SMALL;
        self.held = Pre::default();
        self.aead = Open::new(self.dir.key(), &self.dir.nonce(), &h);
        self.st = St::Body(self.len);
        Ok(())
    }

    /// A piece of a streamed record, decrypted: what to hand up now, the rest held (its last
    /// non-zero byte, the zeros after it, and the byte before it).
    fn stream(&mut self, piece: &[u8], at: usize) -> Option<Out> {
        match piece.iter().rposition(|&b| b != 0) {
            None => {
                self.held.zeros += piece.len();
                None
            }
            Some(last) => {
                let mut pre = core::mem::take(&mut self.held);
                let (lead, len) = if last > 0 {
                    (Some(piece[last - 1]), last - 1)
                } else {
                    // (the byte before is the last one held)
                    (pre.pop(), 0)
                };
                self.held = Pre {
                    lead,
                    byte: Some(piece[last]),
                    zeros: piece.len() - last - 1,
                };
                (len > 0 || !pre.is_empty()).then_some(Out::Data { pre, at, len })
            }
        }
    }

    /// The end of a short record: act on its type.
    fn record_end(&mut self) -> Result<Out, Error> {
        self.stats.small += 1;
        let Some(t) = self.buf[..self.len].iter().rposition(|&b| b != 0) else {
            return Err(Error::NoType);
        };
        match self.buf[t] {
            CT_APPLICATION_DATA => Ok(if t == 0 { Out::None } else { Out::Small(t) }),
            CT_HANDSHAKE => {
                let mut c = 0;
                while c < t {
                    c += self.handshake(c, t)?;
                }
                Ok(match self.n_tickets {
                    0 => Out::None,
                    n => Out::Tickets(n),
                })
            }
            CT_ALERT => {
                if t != 2 {
                    return Err(Error::Malformed);
                }
                match self.buf[1] {
                    0 => {
                        self.closed = true;
                        Ok(Out::Closed)
                    }
                    d => Err(Error::Alert(d)),
                }
            }
            other => Err(Error::ContentType(other)),
        }
    }

    /// Handshake bytes `buf[from..to]`: returns how many were looked at.
    fn handshake(&mut self, from: usize, to: usize) -> Result<usize, Error> {
        match self.hs {
            Hs::Head(have) => {
                let n = (4 - usize::from(have)).min(to - from);
                self.hs_head[usize::from(have)..usize::from(have) + n]
                    .copy_from_slice(&self.buf[from..from + n]);
                let have = have + n as u8;
                self.hs = Hs::Head(have);
                if have == 4 {
                    let h = self.hs_head;
                    let len = u32::from_be_bytes([0, h[1], h[2], h[3]]);
                    self.hs = match h[0] {
                        HS_NEW_SESSION_TICKET => {
                            self.stats.tickets += 1;
                            // (whole in this record: its header began here, its body ends here)
                            let body = from + n;
                            if n == 4
                                && body + len as usize <= to
                                && usize::from(self.n_tickets) < MAX_TICKETS
                            {
                                self.tickets[usize::from(self.n_tickets)] =
                                    (body as u16, len as u16);
                                self.n_tickets += 1;
                            }
                            if len == 0 {
                                Hs::Head(0)
                            } else {
                                Hs::Skip(len)
                            }
                        }
                        HS_KEY_UPDATE if len == 1 => Hs::KeyUpdate,
                        HS_KEY_UPDATE => return Err(Error::Malformed),
                        t => return Err(Error::Handshake(t)),
                    };
                }
                Ok(n)
            }
            Hs::Skip(left) => {
                let n = (left as usize).min(to - from);
                let left = left - n as u32;
                self.hs = if left == 0 {
                    Hs::Head(0)
                } else {
                    Hs::Skip(left)
                };
                Ok(n)
            }
            Hs::KeyUpdate => {
                match self.buf[from] {
                    0 => {}
                    1 => self.update_requested = true,
                    _ => return Err(Error::Malformed),
                }
                // (a key change must end its record: RFC 8446 §5.1)
                if from + 1 != to {
                    return Err(Error::Malformed);
                }
                self.update_after = true;
                self.hs = Hs::Head(0);
                Ok(1)
            }
        }
    }
}
