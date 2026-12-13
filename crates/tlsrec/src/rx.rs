//! The receiving side: records opened in place as their bytes arrive.
//!
//! Every record's data is decrypted where it lies (in the received frame) with the keystream
//! positioned by its offset in the record; the tag is skipped, not checked (the owner's
//! decision: TCP's checksum and the link's CCMP protect the bytes; see the crate's README).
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
//!   padding) and handed up in front of the next piece (as [`Pre`]) once a non-zero byte
//!   follows. At its end the held byte must be 23 (application data); anything else is a
//!   protocol error ([`Error::LongRecord`]) — after its first bytes were handed up as data. Real
//!   servers send handshake messages and alerts in short records.
use chachapoly::{block, whole_blocks, xor_in_place};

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
}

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
        }
    }
}

/// Bytes of a streamed record held back earlier and to be handed up before [`Out::Data`]: one
/// non-zero byte, then `zeros` zero bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pre {
    pub byte: Option<u8>,
    pub zeros: usize,
}

impl Pre {
    pub fn is_empty(&self) -> bool {
        self.byte.is_none() && self.zeros == 0
    }

    pub fn len(&self) -> usize {
        usize::from(self.byte.is_some()) + self.zeros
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
    /// ChaCha20 at the next keystream block; the rest of the current block in `ks[used..]`.
    chacha: [u32; 16],
    ks: [u8; 64],
    used: u8,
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
            chacha: [0; 16],
            ks: [0; 64],
            used: 64,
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

    /// XORs `d` with the record's keystream from where it stands.
    fn xor(&mut self, mut d: &mut [u8]) {
        let used = usize::from(self.used);
        if used < 64 {
            let n = d.len().min(64 - used);
            for (b, k) in d[..n].iter_mut().zip(&self.ks[used..used + n]) {
                *b ^= k;
            }
            self.used += n as u8;
            d = &mut d[n..];
        }
        let n = whole_blocks(d.as_ptr() as usize, d.len());
        if n > 0 {
            // SAFETY: `n` whole blocks as `whole_blocks` allows for this slice
            unsafe { xor_in_place(&mut self.chacha, d.as_mut_ptr(), n) };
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
            for (b, k) in d[..n].iter_mut().zip(&self.ks[..n]) {
                *b ^= k;
            }
            self.used = n as u8;
            d = &mut d[n..];
        }
    }

    /// Takes ciphertext from `input` (decrypting it in place) up to the next thing to hand
    /// up. Returns how many bytes were taken and what to hand up; call again with the rest.
    /// The plaintext of [`Out::Data`] stays valid in `input` (and that of [`Out::Small`] in the
    /// reader) until the next call.
    pub fn step(&mut self, input: &mut [u8]) -> Result<(usize, Out), Error> {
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
                    self.xor(&mut input[at..at + n]);
                    i += n;
                    self.stats.bytes += n as u64;
                    let left = left - n;
                    self.st = if left == 0 {
                        St::Tag(TAG)
                    } else {
                        St::Body(left)
                    };
                    if self.small {
                        let off = self.len - left - n;
                        self.buf[off..off + n].copy_from_slice(&input[at..at + n]);
                        if left == 0 {
                            let out = self.record_end()?;
                            if out != Out::None {
                                return Ok((i, out));
                            }
                        }
                        continue;
                    }
                    let out = self.stream(&input[at..at + n], at);
                    if left == 0 {
                        // the held byte is the content type; zeros after it are padding
                        if self.held.byte != Some(CT_APPLICATION_DATA) {
                            return Err(Error::LongRecord(self.held.byte.unwrap_or(0)));
                        }
                        self.held = Pre::default();
                    }
                    if let Some(out) = out {
                        return Ok((i, out));
                    }
                }
                St::Tag(left) => {
                    let n = left.min(input.len() - i);
                    i += n;
                    if n < left {
                        self.st = St::Tag(left - n);
                        return Ok((i, Out::None));
                    }
                    self.st = St::Header;
                    self.dir.seq += 1;
                    self.stats.records += 1;
                    if core::mem::take(&mut self.update_after) {
                        self.dir.update();
                        self.stats.key_updates += 1;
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
        self.chacha = self.dir.chacha(1);
        self.used = 64;
        self.st = St::Body(self.len);
        Ok(())
    }

    /// A piece of a streamed record, decrypted: what to hand up now, the rest held.
    fn stream(&mut self, piece: &[u8], at: usize) -> Option<Out> {
        match piece.iter().rposition(|&b| b != 0) {
            None => {
                self.held.zeros += piece.len();
                None
            }
            Some(last) => {
                let pre = core::mem::replace(
                    &mut self.held,
                    Pre {
                        byte: Some(piece[last]),
                        zeros: piece.len() - last - 1,
                    },
                );
                (last > 0 || !pre.is_empty()).then_some(Out::Data { pre, at, len: last })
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
