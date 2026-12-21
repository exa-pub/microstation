//! The control path on the SERIAL interface: each message is an endpoint name and the data, as
//! two TLVs with 16-bit lengths (`protocomm_pserial`):
//!
//! ```text
//! 1  len(2)  "RPCRsp" | "RPCEvt"     2  len(2)  the protobuf message
//! ```
//!
//! The host sends its requests to `RPCRsp`; the slave answers there and sends events from
//! `RPCEvt`. A message longer than a frame comes in fragments ([`Reassembly`]).
use alloc::vec::Vec;

use crate::frame::{MAX_PAYLOAD, MORE_FRAGMENT};

/// Requests and their responses.
pub const EP_RESPONSE: &[u8] = b"RPCRsp";
/// Events.
pub const EP_EVENT: &[u8] = b"RPCEvt";

const T_EPNAME: u8 = 1;
const T_DATA: u8 = 2;

/// The largest message after reassembly (`MAX_FRAGMENTABLE_PAYLOAD_SIZE`).
pub const MAX_MESSAGE: usize = 8192;

/// Bytes in front of a request's data.
pub const REQUEST_HEAD: usize = 3 + EP_RESPONSE.len() + 3;

/// Writes the TLV head of a request whose `data_len` bytes follow at `out[REQUEST_HEAD..]`.
pub fn request_head(out: &mut [u8], data_len: usize) {
    out[0] = T_EPNAME;
    out[1..3].copy_from_slice(&(EP_RESPONSE.len() as u16).to_le_bytes());
    out[3..3 + EP_RESPONSE.len()].copy_from_slice(EP_RESPONSE);
    let d = 3 + EP_RESPONSE.len();
    out[d] = T_DATA;
    out[d + 1..d + 3].copy_from_slice(&(data_len as u16).to_le_bytes());
}

/// Where a message came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Endpoint {
    Response,
    Event,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A TLV runs past the end, or one is missing.
    Malformed,
    /// An endpoint this host does not know.
    Endpoint,
    /// Longer than [`MAX_MESSAGE`].
    TooLong,
}

/// The endpoint and the data of a whole message.
pub fn parse(msg: &[u8]) -> Result<(Endpoint, &[u8]), Error> {
    let mut rest = msg;
    let (mut ep, mut data) = (None, None);
    while let [t, l0, l1, more @ ..] = rest {
        let n = usize::from(u16::from_le_bytes([*l0, *l1]));
        let v = more.get(..n).ok_or(Error::Malformed)?;
        match *t {
            T_EPNAME => ep = Some(v),
            T_DATA => data = Some(v),
            _ => return Err(Error::Malformed),
        }
        rest = &more[n..];
    }
    let (Some(ep), Some(data)) = (ep, data) else {
        return Err(Error::Malformed);
    };
    let ep = match ep {
        EP_RESPONSE => Endpoint::Response,
        EP_EVENT => Endpoint::Event,
        _ => return Err(Error::Endpoint),
    };
    Ok((ep, data))
}

/// Joins the fragments of SERIAL frames into messages.
#[derive(Default)]
pub struct Reassembly {
    buf: Vec<u8>,
    /// a message grew too long: its fragments are dropped until its last one
    skip: bool,
    /// the last push completed a message: the next one starts over
    done: bool,
}

impl Reassembly {
    pub const fn new() -> Self {
        Reassembly {
            buf: Vec::new(),
            skip: false,
            done: false,
        }
    }

    /// One frame's payload and flags; the whole message once its last fragment is in.
    /// `Err(TooLong)` once for a message that does not fit.
    pub fn push(&mut self, flags: u8, payload: &[u8]) -> Result<Option<&[u8]>, Error> {
        let more = flags & MORE_FRAGMENT != 0;
        if core::mem::take(&mut self.done) {
            self.buf.clear();
        }
        if self.skip {
            self.skip = more;
            return Ok(None);
        }
        if self.buf.len() + payload.len() > MAX_MESSAGE {
            self.buf.clear();
            self.skip = more;
            return Err(Error::TooLong);
        }
        if self.buf.capacity() == 0 {
            self.buf.reserve(MAX_PAYLOAD);
        }
        self.buf.extend_from_slice(payload);
        if more {
            return Ok(None);
        }
        self.done = true;
        Ok(Some(&self.buf))
    }
}
