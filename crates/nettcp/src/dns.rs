//! A DNS lookup of an A record over UDP (RFC 1035), as a state machine without I/O: the query,
//! when to send it again and to which server, what an answer says. Time in milliseconds.
//!
//! One question per query, recursion desired. The servers (from DHCP) are asked in turn: 1, 2,
//! 3, 4 s apart, 10 s in all. The first A record of the answer section is the address (CNAMEs
//! before it are the way there). No cache: the station looks a host up per connection, as it
//! did with smoltcp's resolver.
use crate::wire::Ip;

pub const PORT: u16 = 53;
/// The longest query: a 253-character name takes 255 bytes, plus header and question.
pub const MAX_QUERY: usize = 12 + 255 + 4;

/// Waits after each send; the lookup fails after the last.
const WAIT_MS: [u64; 4] = [1000, 2000, 3000, 4000];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The name is not one that can be asked for (empty, a label over 63 bytes, too long).
    BadName,
    /// The server says there is no such name, or the name has no address.
    NotFound,
    /// No answer from any server.
    TimedOut,
    /// No server to ask.
    NoServer,
}

/// What [`Lookup::poll`] wants done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Send the query (`len` bytes, written into the buffer given) to `server`:53.
    Send { server: Ip, len: usize },
    /// Nothing until then (or an answer).
    Wait(u64),
    /// No answer: give up.
    Fail(Error),
}

/// One lookup in progress.
pub struct Lookup {
    id: u16,
    servers: [Ip; 3],
    n: usize,
    sent: usize,
    next_at: u64,
    query: [u8; MAX_QUERY],
    query_len: usize,
}

impl Lookup {
    /// A lookup of `name` with query id `id` (random), asking `servers` in turn.
    pub fn new(name: &str, id: u16, servers: &[Ip]) -> Result<Self, Error> {
        if servers.is_empty() {
            return Err(Error::NoServer);
        }
        let mut l = Self {
            id,
            servers: [[0; 4]; 3],
            n: servers.len().min(3),
            sent: 0,
            next_at: 0,
            query: [0; MAX_QUERY],
            query_len: 0,
        };
        l.servers[..l.n].copy_from_slice(&servers[..l.n]);
        l.query_len = write_query(&mut l.query, id, name).ok_or(Error::BadName)?;
        Ok(l)
    }

    /// The query's id (the answer carries it).
    pub fn id(&self) -> u16 {
        self.id
    }

    /// The next thing to do; `out` takes the query to send (at least [`MAX_QUERY`] bytes).
    pub fn poll(&mut self, now: u64, out: &mut [u8]) -> Step {
        if now < self.next_at {
            return Step::Wait(self.next_at);
        }
        let Some(wait) = WAIT_MS.get(self.sent) else {
            return Step::Fail(Error::TimedOut);
        };
        let server = self.servers[self.sent % self.n];
        self.sent += 1;
        self.next_at = now + wait;
        out[..self.query_len].copy_from_slice(&self.query[..self.query_len]);
        Step::Send {
            server,
            len: self.query_len,
        }
    }

    /// A datagram from a server's port 53 (its UDP payload): `None` if it is not the answer
    /// (another id, not a response, a server failure: the next server is asked in time),
    /// else the address or why there is none.
    pub fn input(&self, msg: &[u8]) -> Option<Result<Ip, Error>> {
        answer(msg, self.id)
    }
}

/// A query for the A record of `name` into `out`; `None` if the name cannot be asked for.
fn write_query(out: &mut [u8], id: u16, name: &str) -> Option<usize> {
    let name = name.strip_suffix('.').unwrap_or(name);
    if name.is_empty() || name.len() > 253 {
        return None;
    }
    out[..12].copy_from_slice(&[0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    out[..2].copy_from_slice(&id.to_be_bytes());
    let mut i = 12;
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        out[i] = label.len() as u8;
        out[i + 1..i + 1 + label.len()].copy_from_slice(label.as_bytes());
        i += 1 + label.len();
    }
    // root, type A, class IN
    out[i..i + 5].copy_from_slice(&[0, 0, 1, 0, 1]);
    Some(i + 5)
}

fn be16(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]))
}

/// Past a name (labels, perhaps ending in a compression pointer) that starts at `i`.
fn skip_name(b: &[u8], mut i: usize) -> Option<usize> {
    loop {
        let len = *b.get(i)?;
        match len {
            0 => return Some(i + 1),
            l if l & 0xc0 == 0xc0 => return Some(i + 2),
            l if l & 0xc0 == 0 => i += 1 + usize::from(l),
            _ => return None,
        }
    }
}

/// What a datagram from a server's port 53 says to the query `id` (see [`Lookup::input`]).
pub fn answer(b: &[u8], id: u16) -> Option<Result<Ip, Error>> {
    let flags = be16(b, 2)?;
    // our id, a response, a standard query's
    if be16(b, 0)? != id || flags & 0x8000 == 0 || flags & 0x7800 != 0 {
        return None;
    }
    match flags & 0x000f {
        0 => {}
        3 => return Some(Err(Error::NotFound)),
        // a server failure, a refusal: perhaps the next server knows
        _ => return None,
    }
    let (qd, an) = (be16(b, 4)?, be16(b, 6)?);
    let mut i = 12;
    for _ in 0..qd {
        i = skip_name(b, i)? + 4;
    }
    for _ in 0..an {
        i = skip_name(b, i)?;
        let (ty, class, len) = (be16(b, i)?, be16(b, i + 2)?, usize::from(be16(b, i + 8)?));
        let data = b.get(i + 10..i + 10 + len)?;
        if ty == 1 && class == 1 && len == 4 {
            return Some(Ok([data[0], data[1], data[2], data[3]]));
        }
        i += 10 + len;
    }
    Some(Err(Error::NotFound))
}
