//! The frame on the transport: a 12-byte header (`esp_payload_header`), then the payload.
//!
//! ```text
//! 0      if_type (bits 0-3), if_num (bits 4-7)
//! 1      flags (MORE_FRAGMENT, ...)
//! 2..4   len: the payload's bytes (little-endian)
//! 4..6   offset: where the payload starts (12)
//! 6..8   checksum: the byte sum of header and payload, this field counted as zero
//! 8..10  seq_num
//! 10     throttle_cmd (bits 0-1)
//! 11     priv_pkt_type (PRIV), hci_pkt_type (HCI)
//! ```
//!
//! The slave sends frames back to back (SDIO streaming mode): [`Frames`] splits what one read
//! brought. A frame that cannot be parsed ends the stream: what follows it cannot be found. A
//! 3.0 slave that aggregates pads each frame to 4 bytes and ends the aggregate with a header of
//! length 0 (or with the padding).
use core::ops::Range;

/// Bytes of the header.
pub const HEADER: usize = 12;
/// The largest frame, header included (`ESP_TRANSPORT_SDIO_MAX_BUF_SIZE`).
pub const MAX_FRAME: usize = 1536;
/// The largest payload of one frame.
pub const MAX_PAYLOAD: usize = MAX_FRAME - HEADER;

/// `flags`: more fragments of the same message follow (SERIAL).
pub const MORE_FRAGMENT: u8 = 1 << 0;
/// `flags`: a frame that woke the host.
pub const WAKEUP: u8 = 1 << 1;

/// `priv_pkt_type` of a PRIV frame that carries an event.
pub const PRIV_EVENT: u8 = 0x33;

/// The interfaces (`esp_hosted_if_type_t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Iface {
    /// The WiFi station: Ethernet II frames.
    Sta = 1,
    Ap = 2,
    /// The control path: RPC messages in endpoint TLVs (`serial`).
    Serial = 3,
    Hci = 4,
    /// The transport's own: the start-up handshake (`init`).
    Priv = 5,
    Test = 6,
    Eth = 7,
}

impl Iface {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Iface::Sta,
            2 => Iface::Ap,
            3 => Iface::Serial,
            4 => Iface::Hci,
            5 => Iface::Priv,
            6 => Iface::Test,
            7 => Iface::Eth,
            _ => return None,
        })
    }
}

/// Why a frame was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Fewer bytes than a header, or than the header says.
    Short,
    /// The payload does not start right after the header.
    Offset,
    /// No payload, or more than a frame holds.
    Length,
    /// The byte sum does not match.
    Checksum,
}

/// A parsed frame: where its payload is, in the bytes it was parsed from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// `if_type`, as sent (an unknown one is the caller's to drop).
    pub iface: u8,
    pub if_num: u8,
    pub flags: u8,
    pub seq: u16,
    pub throttle: u8,
    pub pkt_type: u8,
    /// The payload, as positions in the parsed bytes.
    pub payload: Range<usize>,
}

impl Frame {
    /// The frame's bytes from its header to the end of its payload.
    pub fn len(&self) -> usize {
        self.payload.end - (self.payload.start - HEADER)
    }

    pub fn is_empty(&self) -> bool {
        self.payload.is_empty()
    }
}

/// The byte sum of `bytes`, as the slave counts it.
pub fn checksum(bytes: &[u8]) -> u16 {
    bytes
        .iter()
        .fold(0u16, |s, &b| s.wrapping_add(u16::from(b)))
}

/// Writes the header in front of a payload of `len` bytes that is already at `buf[HEADER..]`,
/// and its checksum. `buf` holds at least `HEADER + len` bytes.
pub fn seal(buf: &mut [u8], iface: Iface, flags: u8, len: usize, seq: u16, pkt_type: u8) {
    debug_assert!(len <= MAX_PAYLOAD && buf.len() >= HEADER + len);
    let h = &mut buf[..HEADER];
    h[0] = iface as u8;
    h[1] = flags;
    h[2..4].copy_from_slice(&(len as u16).to_le_bytes());
    h[4..6].copy_from_slice(&(HEADER as u16).to_le_bytes());
    h[6..8].fill(0);
    h[8..10].copy_from_slice(&seq.to_le_bytes());
    h[10] = 0;
    h[11] = pkt_type;
    let sum = checksum(&buf[..HEADER + len]);
    buf[6..8].copy_from_slice(&sum.to_le_bytes());
}

/// Parses the frame at the start of `buf`; with `verify`, its checksum is checked too (the
/// slave sends one when its capabilities say so).
pub fn parse(buf: &[u8], verify: bool) -> Result<Frame, Error> {
    if buf.len() < HEADER {
        return Err(Error::Short);
    }
    let len = usize::from(u16::from_le_bytes([buf[2], buf[3]]));
    let offset = usize::from(u16::from_le_bytes([buf[4], buf[5]]));
    if offset != HEADER {
        return Err(Error::Offset);
    }
    if len == 0 || len > MAX_PAYLOAD {
        return Err(Error::Length);
    }
    if buf.len() < HEADER + len {
        return Err(Error::Short);
    }
    if verify {
        let sent = u16::from_le_bytes([buf[6], buf[7]]);
        let sum = checksum(&buf[..HEADER + len])
            .wrapping_sub(u16::from(buf[6]))
            .wrapping_sub(u16::from(buf[7]));
        if sum != sent {
            return Err(Error::Checksum);
        }
    }
    Ok(Frame {
        iface: buf[0] & 0x0f,
        if_num: buf[0] >> 4,
        flags: buf[1],
        seq: u16::from_le_bytes([buf[8], buf[9]]),
        throttle: buf[10] & 0x03,
        pkt_type: buf[11],
        payload: HEADER..HEADER + len,
    })
}

/// The frames of a stream, one after another; `Err` once, then nothing (the bytes after a
/// frame that cannot be parsed cannot be found), and `Err(Short)` for a frame cut off at the end
/// (the caller keeps its bytes for the next read: [`Frames::rest`]).
pub struct Frames<'a> {
    buf: &'a [u8],
    at: usize,
    verify: bool,
    aggregated: bool,
    done: bool,
}

impl<'a> Frames<'a> {
    /// `buf` starts with a frame; `aggregated`: the slave's frames are padded to 4 bytes from
    /// there (see the module).
    pub fn new(buf: &'a [u8], verify: bool, aggregated: bool) -> Self {
        Frames {
            buf,
            at: 0,
            verify,
            aggregated,
            done: false,
        }
    }

    /// Where the bytes not yet taken start: after the last complete frame.
    pub fn rest(&self) -> usize {
        self.at
    }
}

impl Iterator for Frames<'_> {
    type Item = Result<Frame, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done || self.at == self.buf.len() {
            return None;
        }
        let rest = &self.buf[self.at..];
        // (the end of an aggregate: what follows is padding)
        if self.aggregated && rest.len() >= HEADER && rest[2..4] == [0, 0] {
            self.at = self.buf.len();
            return None;
        }
        match parse(rest, self.verify) {
            Ok(mut f) => {
                let start = self.at;
                f.payload = start + f.payload.start..start + f.payload.end;
                self.at = if self.aggregated {
                    ((f.payload.end + 3) & !3).min(self.buf.len())
                } else {
                    f.payload.end
                };
                Some(Ok(f))
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}
