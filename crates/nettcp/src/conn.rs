//! One TCP connection, as a state machine without I/O: segments go in ([`Conn::input`]),
//! segments come out ([`Conn::poll_output`]), time is a number of milliseconds the caller
//! passes in.
//!
//! The receive side keeps no buffer of its own. A segment that arrives in order is *parked*:
//! the frame it came in stays as it is, and the reader is later given its payload — copied
//! ([`Conn::recv`]) or as the frame itself ([`Conn::recv_seg`]). The window announced does not
//! depend on how much is parked: its right edge is what the reader has taken plus W —
//! [`Config::window`], or more for a peer far away ([`Config::window_rate`]). A reader that
//! falls behind fills the park; above [`Config::park_hard`] of the radio's frames the
//! connection keeps what arrives as a copy (the store, [`Config::store`]; the caller makes copies, see
//! [`Conn::wants_copy`]) or, without room for one, drops it (the sender sends it again).
//! Segments that arrive ahead of a gap go to the store too and are reported with SACK.
use alloc::{boxed::Box, vec::Vec};

use crate::{
    ring::Ring,
    sendbuf::SendBuf,
    wire::{seq_le, seq_lt, Header, Ip, Segment, ACK, FIN, PSH, RST, SYN},
};

/// Parked segments a connection can hold at most (whatever [`Config::park_hard`] says).
pub const PARK_CAP: usize = 16;
/// Segments ahead of a gap a connection keeps at most in the radio's frames (not copies),
/// within `park_hard`.
pub const OOO_CAP: usize = 8;

/// A segment in the store: in order behind a full park, or ahead of a gap.
struct Stored<F> {
    seq: u32,
    fin: bool,
    seg: Seg<F>,
}

/// A received frame, owned: the payload is handed out as a slice of it.
pub trait Frame {
    fn bytes(&self) -> &[u8];
    fn bytes_mut(&mut self) -> &mut [u8];
    /// A copy of a segment's payload, made for the store ([`Conn::wants_copy`]): it does not
    /// hold one of the radio's buffers and does not count against `park_hard`.
    fn is_copy(&self) -> bool {
        false
    }
}

/// A received segment's payload, in its frame: `frame.bytes()[start..end]`.
pub struct Seg<F> {
    pub frame: F,
    pub start: u16,
    pub end: u16,
}

impl<F: Frame> Seg<F> {
    pub fn len(&self) -> usize {
        usize::from(self.end - self.start)
    }

    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    pub fn data(&self) -> &[u8] {
        &self.frame.bytes()[usize::from(self.start)..usize::from(self.end)]
    }

    /// The payload, to be read or changed in place (decrypted, say).
    pub fn data_mut(&mut self) -> &mut [u8] {
        let (s, e) = (usize::from(self.start), usize::from(self.end));
        &mut self.frame.bytes_mut()[s..e]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Our MSS (MTU − 40).
    pub mss: u16,
    /// The receive window announced: its right edge is what the reader has taken plus this
    /// (W; at least, see `window_rate`).
    pub window: u32,
    /// W follows the shortest round trip seen: `window_rate` bytes per second of it, at least
    /// `window` and at most `window_max` (0: W is `window`). A peer far away needs its
    /// bandwidth–delay product in flight; the bytes beyond it are what arrives faster than
    /// the reader takes them, and `window` is what a busy reader can leave in flight near by.
    pub window_rate: u32,
    /// The most W may grow to with the round trip (the window scale offered fits it).
    pub window_max: u32,
    /// At most this many of the radio's frames held, parked and stored (≤ [`PARK_CAP`]); a
    /// segment beyond is kept as a copy if the store has room, else dropped.
    pub park_hard: usize,
    /// Copies a connection keeps at most in its store: segments that arrive ahead of a gap
    /// (they wait a round trip for the repair), and in-order ones while `park_hard` of the
    /// radio's frames are held. 0: no copies (ahead of a gap at most [`OOO_CAP`] frames are
    /// kept, within `park_hard`).
    pub store: usize,
    /// Longest an ACK waits for a second segment.
    pub ack_delay_ms: u64,
    pub rto_init_ms: u64,
    pub rto_min_ms: u64,
    pub rto_max_ms: u64,
    /// Data unacknowledged this long without progress (no ACK moved it, the peer's window
    /// open): the connection is given up, whatever else the peer sends meanwhile.
    pub user_timeout_ms: u64,
    /// Initial congestion window, segments.
    pub init_cwnd: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl Config {
    pub const DEFAULT: Self = Self {
        mss: 1460,
        window: 128 * 1024,
        window_rate: 0,
        window_max: 0,
        park_hard: 16,
        store: 0,
        ack_delay_ms: 10,
        rto_init_ms: 1000,
        rto_min_ms: 200,
        rto_max_ms: 60_000,
        user_timeout_ms: 60_000,
        init_cwnd: 10,
    };

    /// The window scale we offer: the smallest shift that lets the largest window fit 16 bits.
    pub fn wscale(&self) -> u8 {
        let w = self.window.max(self.window_max);
        let mut s = 0;
        while s < 14 && (w >> s) > 0xffff {
            s += 1;
        }
        s
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    SynSent,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
    Closed,
}

/// Why a connection ended other than by an orderly close.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The peer answered the SYN with a reset.
    Refused,
    /// The peer reset the connection.
    Reset,
    /// No answer from the peer in time.
    TimedOut,
    /// This side aborted it.
    Aborted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoError {
    /// Nothing to do now: wait.
    WouldBlock,
    /// The connection has ended (or is ending in this direction).
    Closed,
    Failed(Error),
}

/// Counters of one connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub segs_in: u32,
    pub bytes_in: u32,
    /// Payload segments that were (partly) old: the sender sent them again.
    pub dup_in: u32,
    /// Segments that arrived ahead of a gap, kept until it was filled.
    pub ooo_kept: u32,
    /// Segments that arrived ahead of a gap, dropped (no room to keep them).
    pub ooo_dropped: u32,
    /// In-order segments dropped because the park was full.
    pub overflow_dropped: u32,
    /// Segments kept as copies (ahead of a gap, or in order behind a full park).
    pub copied: u32,
    /// In-order segments kept in the store behind a full park (acknowledged, not dropped).
    pub spilled: u32,
    pub segs_out: u32,
    pub acks_out: u32,
    pub retransmits: u32,
    pub rtos: u32,
    pub fast_retransmits: u32,
}

/// What an input changed, for whoever waits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Wake {
    pub readable: bool,
    pub writable: bool,
}

pub struct Conn<F> {
    cfg: Config,
    pub local: (Ip, u16),
    pub remote: (Ip, u16),
    state: State,
    error: Option<Error>,

    // receive
    rcv_nxt: u32,
    /// Sequence number up to which the reader has taken the data.
    consumed: u32,
    /// The right edge of the window last announced.
    adv_edge: u32,
    rcv_wscale: u8,
    park: Ring<Seg<F>, PARK_CAP>,
    /// The sequence number after the park's last byte: where the next parked segment starts.
    park_end: u32,
    /// Segments not in the park, by sequence number: in order behind a full park (below
    /// `rcv_nxt`: acknowledged) and ahead of a gap (beyond it: reported with SACK).
    store: Vec<Stored<F>>,
    /// The radio's frames held (not copies), parked and stored.
    radio: usize,
    last_ooo: u32,
    /// The peer may be told about them (SACK permitted on both sides).
    sack: bool,
    fin_in: bool,
    /// When an ACK is due (0: at once).
    ack_due: Option<u64>,
    segs_unacked: u8,
    /// A segment was dropped for want of room since the reader last took something.
    overflowed: bool,

    // send
    iss: u32,
    snd_una: u32,
    snd_nxt: u32,
    snd_max: u32,
    snd_wnd: u32,
    snd_wl1: u32,
    snd_wl2: u32,
    snd_wscale: u8,
    snd_mss: u32,
    sbuf: SendBuf,
    /// The application has closed its side (a FIN follows the data).
    fin_queued: bool,
    /// The FIN's sequence number, once sent.
    fin_seq: Option<u32>,
    cwnd: u32,
    ssthresh: u32,
    dupacks: u32,
    recover: u32,
    in_recovery: bool,
    retx_now: bool,
    srtt: Option<u64>,
    /// The shortest round trip seen (ms).
    rtt_min: Option<u64>,
    /// The reader's limit on W ([`Conn::set_window`]).
    limit: u32,
    rttvar: u64,
    rto: u64,
    rtt_probe: Option<(u32, u64)>,
    rto_at: Option<u64>,
    persist_at: Option<u64>,
    force_one: bool,
    /// The last progress of what we sent (an ACK that moved it, or the peer's window closed),
    /// or the moment data began to wait for an acknowledgement.
    idle_since: u64,
    rst_due: bool,
    time_wait_until: Option<u64>,
    pub stats: Stats,
}

impl<F: Frame> Conn<F> {
    /// An active open: the SYN goes out at the next [`Conn::poll_output`].
    pub fn connect(
        cfg: Config,
        local: (Ip, u16),
        remote: (Ip, u16),
        iss: u32,
        sbuf: Box<[u8]>,
        now: u64,
    ) -> Self {
        Self {
            cfg,
            local,
            remote,
            state: State::SynSent,
            error: None,
            rcv_nxt: 0,
            consumed: 0,
            adv_edge: 0,
            rcv_wscale: 0,
            park: Ring::new(),
            park_end: 0,
            store: Vec::new(),
            radio: 0,
            last_ooo: 0,
            sack: false,
            fin_in: false,
            ack_due: None,
            segs_unacked: 0,
            overflowed: false,
            iss,
            snd_una: iss,
            snd_nxt: iss,
            snd_max: iss,
            snd_wnd: 0,
            snd_wl1: 0,
            snd_wl2: 0,
            snd_wscale: 0,
            snd_mss: 536,
            sbuf: SendBuf::new(sbuf),
            fin_queued: false,
            fin_seq: None,
            cwnd: 0,
            ssthresh: u32::MAX,
            dupacks: 0,
            recover: iss,
            in_recovery: false,
            retx_now: false,
            srtt: None,
            rtt_min: None,
            limit: u32::MAX,
            rttvar: 0,
            rto: cfg.rto_init_ms,
            rtt_probe: None,
            rto_at: None,
            persist_at: None,
            force_one: false,
            idle_since: now,
            rst_due: false,
            time_wait_until: None,
            stats: Stats::default(),
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn error(&self) -> Option<Error> {
        self.error
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Change the receive side's settings (park limits; the window takes effect at the next
    /// segment sent, within the scale agreed at the start).
    pub fn set_config(&mut self, cfg: Config) {
        self.cfg = cfg;
    }

    /// Send-side variables, for tests and counters: (cwnd, ssthresh, una, nxt, max, wnd, rto).
    #[doc(hidden)]
    pub fn send_vars(&self) -> (u32, u32, u32, u32, u32, u32, u64) {
        (
            self.cwnd,
            self.ssthresh,
            self.snd_una,
            self.snd_nxt,
            self.snd_max,
            self.snd_wnd,
            self.rto,
        )
    }

    /// Receive-side variables, for counters: (rcv_nxt, consumed, park_end, adv_edge, parked,
    /// stored, the radio's frames held).
    #[doc(hidden)]
    pub fn recv_vars(&self) -> (u32, u32, u32, u32, usize, usize, usize) {
        (
            self.rcv_nxt,
            self.consumed,
            self.park_end,
            self.adv_edge,
            self.park.len(),
            self.store.len(),
            self.radio,
        )
    }

    /// Bytes received in order, waiting for the reader (parked and stored).
    pub fn parked_bytes(&self) -> usize {
        self.park_end.wrapping_sub(self.consumed) as usize + self.stored_in_order()
    }

    /// Bytes stored behind the park (in order, acknowledged).
    fn stored_in_order(&self) -> usize {
        let to = if self.fin_in {
            self.rcv_nxt.wrapping_sub(1)
        } else {
            self.rcv_nxt
        };
        to.wrapping_sub(self.park_end) as usize
    }

    /// The radio's frames this connection holds (parked and stored).
    pub fn radio_held(&self) -> usize {
        self.radio
    }

    /// Copies in the store.
    pub fn copies_stored(&self) -> usize {
        self.store.iter().filter(|o| o.seg.frame.is_copy()).count()
    }

    pub fn parked(&self) -> usize {
        self.park.len()
    }

    /// Should this segment for the connection be given to [`Conn::input`] as a copy
    /// ([`Frame::is_copy`]) instead of in its frame? Yes when it would not go straight into
    /// the park — it is ahead of a gap, or in order while `park_hard` of the radio's frames
    /// are held (or something waits in the store before it) — and the store has room for a
    /// copy. The caller then copies the payload, frees the frame and passes the copy with the
    /// segment's payload bounds set to it. The in-order path costs a few comparisons here.
    pub fn wants_copy(&self, seg: &Segment) -> bool {
        if self.cfg.store == 0
            || seg.is_empty()
            || !matches!(
                self.state,
                State::Established | State::FinWait1 | State::FinWait2
            )
        {
            return false;
        }
        if seq_le(seg.seq, self.rcv_nxt) {
            if self.park_end == self.rcv_nxt && self.radio < self.hard() && !self.park.is_full() {
                return false;
            }
            if seq_le(seg.seq.wrapping_add(seg.len() as u32), self.rcv_nxt) {
                return false;
            }
        } else if !seq_lt(seg.seq, self.rcv_nxt.wrapping_add(self.rcv_wnd())) {
            return false;
        }
        self.copies_stored() < self.cfg.store
    }

    /// Room in the send buffer.
    pub fn send_room(&self) -> usize {
        if self.fin_queued {
            0
        } else {
            self.sbuf.free()
        }
    }

    /// Everything written (and the FIN, if closed) has been acknowledged.
    pub fn all_acked(&self) -> bool {
        self.sbuf.is_empty()
            && self.snd_una == self.snd_max
            && (!self.fin_queued || self.fin_acked())
    }

    /// The slot may be forgotten: nothing more to send, nothing more expected.
    pub fn finished(&self) -> bool {
        self.state == State::Closed && !self.rst_due
    }

    fn fin_acked(&self) -> bool {
        matches!(self.fin_seq, Some(f) if seq_lt(f, self.snd_una))
    }

    fn data_end(&self) -> u32 {
        self.snd_una.wrapping_add(self.sbuf.len() as u32)
    }

    /// W: what is offered beyond what the reader has taken — [`Config::window`], more for a
    /// far peer ([`Config::window_rate`]), less if the reader says so ([`Conn::set_window`]).
    pub fn window(&self) -> u32 {
        let w = match self.rtt_min {
            Some(rtt) if self.cfg.window_rate > 0 => {
                let w = u64::from(self.cfg.window_rate) * rtt / 1000;
                w.clamp(
                    u64::from(self.cfg.window),
                    u64::from(self.cfg.window.max(self.cfg.window_max)),
                ) as u32
            }
            _ => self.cfg.window,
        };
        w.min(self.limit)
    }

    /// The shortest round trip seen, ms.
    pub fn rtt_min(&self) -> Option<u64> {
        self.rtt_min
    }

    fn rcv_edge(&self) -> u32 {
        let edge = self.consumed.wrapping_add(self.window());
        if seq_lt(edge, self.adv_edge) {
            self.adv_edge
        } else {
            edge
        }
    }

    fn rcv_wnd(&self) -> u32 {
        let w = self.rcv_edge().wrapping_sub(self.rcv_nxt);
        if (w as i32) < 0 {
            0
        } else {
            w
        }
    }

    fn close_with(&mut self, e: Option<Error>, free: &mut impl FnMut(F)) {
        self.state = State::Closed;
        if self.error.is_none() {
            self.error = e;
        }
        self.rto_at = None;
        self.persist_at = None;
        self.ack_due = None;
        self.drain(free);
    }

    // -------------------------------------------------------------------------------------
    // input

    /// A segment for this connection (addresses and ports already matched). Frames that are
    /// not kept are given to `free`.
    pub fn input(&mut self, seg: &Segment, frame: F, now: u64, free: &mut impl FnMut(F)) -> Wake {
        self.stats.segs_in += 1;
        let mut wake = Wake::default();
        if self.state == State::Closed {
            free(frame);
            return wake;
        }
        // (the user timeout counts from the last progress of what we sent — an ACK that moved,
        // or a peer that closed its window and so asks us to wait — not from any segment: a
        // peer that keeps sending while what we sent never arrives would keep it from firing)
        if seg.has(ACK) && seg.window == 0 {
            self.idle_since = now;
        }
        if self.state == State::SynSent {
            self.input_syn_sent(seg, now, &mut wake, free);
            free(frame);
            return wake;
        }
        let len = seg.seq_len();
        let wnd = self.rcv_wnd();
        let end = seg.seq.wrapping_add(len);
        let acceptable = if len == 0 {
            seq_le(self.rcv_nxt, seg.seq) && seq_lt(seg.seq, self.rcv_nxt.wrapping_add(wnd.max(1)))
        } else {
            seq_lt(seg.seq, self.rcv_nxt.wrapping_add(wnd)) && seq_lt(self.rcv_nxt, end)
        };
        if !acceptable {
            if !seg.has(RST) {
                if !seg.is_empty() && seq_le(end, self.rcv_nxt) {
                    self.stats.dup_in += 1;
                }
                self.ack_due = Some(now);
            }
            free(frame);
            return wake;
        }
        if seg.has(RST) {
            self.close_with(Some(Error::Reset), free);
            free(frame);
            wake.readable = true;
            wake.writable = true;
            return wake;
        }
        if seg.has(SYN) || !seg.has(ACK) {
            if seg.has(SYN) {
                self.ack_due = Some(now);
            }
            free(frame);
            return wake;
        }
        // the acknowledgement
        if seq_lt(self.snd_max, seg.ack) {
            self.ack_due = Some(now);
            free(frame);
            return wake;
        }
        if seq_le(self.snd_una, seg.ack) {
            let old_wnd = self.snd_wnd;
            if seq_lt(self.snd_wl1, seg.seq)
                || (self.snd_wl1 == seg.seq && seq_le(self.snd_wl2, seg.ack))
            {
                self.snd_wnd = u32::from(seg.window) << self.snd_wscale;
                self.snd_wl1 = seg.seq;
                self.snd_wl2 = seg.ack;
                if self.snd_wnd > 0 {
                    self.persist_at = None;
                }
                if self.snd_wnd > old_wnd {
                    wake.writable = true;
                }
            }
            if seg.ack == self.snd_una {
                if seg.is_empty()
                    && !seg.has(FIN)
                    && self.snd_una != self.snd_max
                    && self.snd_wnd == old_wnd
                {
                    self.on_dupack();
                }
            } else {
                self.on_new_ack(seg.ack, now, &mut wake);
                if self.state == State::Closed {
                    free(frame);
                    return wake;
                }
            }
        }
        // the payload
        let mut kept = Some(frame);
        let mut fin_now = seg.has(FIN);
        if !seg.is_empty()
            && matches!(
                self.state,
                State::Established | State::FinWait1 | State::FinWait2
            )
        {
            let mut start = seg.start;
            if seq_lt(seg.seq, self.rcv_nxt) {
                // partly old: keep the new part
                start += self.rcv_nxt.wrapping_sub(seg.seq) as usize;
                self.stats.dup_in += 1;
            }
            if seq_le(seg.seq, self.rcv_nxt) {
                let copy = kept.as_ref().unwrap().is_copy();
                // (the radio's frames held stay within `park_hard`: the store gives up the
                // frame furthest ahead of a gap for one in order)
                if !copy && self.radio >= self.hard() {
                    self.evict_ooo(free);
                }
                let fits = copy || self.radio < self.hard();
                let s = Seg {
                    frame: kept.take().unwrap(),
                    start: start as u16,
                    end: seg.end as u16,
                };
                if fits && self.park_end == self.rcv_nxt && !self.park.is_full() {
                    // (the hot path: in order, straight into the park)
                    self.accept(s.len() as u32, now);
                    self.radio += usize::from(!copy);
                    self.stats.copied += u32::from(copy);
                    self.park_push(s, &mut wake);
                } else if fits && self.store_room(copy) {
                    // behind a full park: kept in the store, acknowledged
                    let n = s.len() as u32;
                    let at = self.store_pos(self.rcv_nxt);
                    self.store.insert(
                        at,
                        Stored {
                            seq: self.rcv_nxt,
                            fin: false,
                            seg: s,
                        },
                    );
                    self.radio += usize::from(!copy);
                    self.stats.copied += u32::from(copy);
                    self.stats.spilled += 1;
                    self.accept(n, now);
                } else {
                    kept = Some(s.frame);
                    self.stats.overflow_dropped += 1;
                    self.overflowed = true;
                    fin_now = false;
                }
                if kept.is_none() && !self.store.is_empty() && self.settle(now, &mut wake, free) {
                    // a hole is filled (or narrowed): say so at once
                    self.ack_due = Some(now);
                }
            } else {
                // ahead of a gap: kept for a while if there is room, told at once either way
                self.ack_due = Some(now);
                let f = kept.take().unwrap();
                if let Some(f) = self.store_ooo(seg, f, now) {
                    self.stats.ooo_dropped += 1;
                    free(f);
                }
                fin_now = false;
            }
        }
        if fin_now && seg.seq.wrapping_add(seg.len() as u32) == self.rcv_nxt && !self.fin_in {
            self.on_fin(now, &mut wake);
        } else if seg.has(FIN) && self.fin_in {
            // a FIN sent again: our ACK was lost
            self.ack_due = Some(now);
        }
        if let Some(f) = kept {
            free(f);
        }
        wake
    }

    fn on_fin(&mut self, now: u64, wake: &mut Wake) {
        self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
        self.fin_in = true;
        self.ack_due = Some(now);
        wake.readable = true;
        self.state = match self.state {
            State::Established => State::CloseWait,
            State::FinWait1 if self.fin_acked() => self.enter_time_wait(now),
            State::FinWait1 => State::Closing,
            State::FinWait2 => self.enter_time_wait(now),
            s => s,
        };
    }

    /// In-order bytes from `rcv_nxt` on are held now (parked or stored): acknowledge them.
    fn accept(&mut self, n: u32, now: u64) {
        self.rcv_nxt = self.rcv_nxt.wrapping_add(n);
        self.stats.bytes_in += n;
        self.segs_unacked += 1;
        if self.segs_unacked >= 2 {
            self.ack_due = Some(now);
        } else if self.ack_due.is_none() {
            self.ack_due = Some(now + self.cfg.ack_delay_ms);
        }
    }

    /// A segment that starts at `park_end` into the park (which has room).
    fn park_push(&mut self, parked: Seg<F>, wake: &mut Wake) {
        self.park_end = self.park_end.wrapping_add(parked.len() as u32);
        let _ = self.park.push_back(parked);
        wake.readable = true;
    }

    fn hard(&self) -> usize {
        self.cfg.park_hard.min(PARK_CAP)
    }

    /// Room in the store for one more: a copy within `store`, a frame of the radio's within
    /// [`OOO_CAP`] (the caller checks `park_hard`).
    fn store_room(&mut self, copy: bool) -> bool {
        let room = if copy {
            self.copies_stored() < self.cfg.store
        } else {
            self.store.len() - self.copies_stored() < OOO_CAP
        };
        // (allocated when first needed, for all it may hold)
        let want = (self.cfg.store + OOO_CAP).max(self.store.len() + 1);
        room && self
            .store
            .try_reserve_exact(want - self.store.len())
            .is_ok()
    }

    /// Where a segment starting at `seq` goes in the store (after those at or before it).
    fn store_pos(&self, seq: u32) -> usize {
        self.store
            .iter()
            .position(|o| seq_lt(seq, o.seq))
            .unwrap_or(self.store.len())
    }

    /// The store holds segments ahead of a gap.
    fn has_ahead(&self) -> bool {
        self.store
            .last()
            .is_some_and(|o| seq_lt(self.rcv_nxt, o.seq))
    }

    fn unstore(&mut self, i: usize) -> Stored<F> {
        let o = self.store.remove(i);
        if !o.seg.frame.is_copy() {
            self.radio -= 1;
        }
        o
    }

    /// Drop the radio's frame furthest ahead of a gap.
    fn evict_ooo(&mut self, free: &mut impl FnMut(F)) {
        let rcv_nxt = self.rcv_nxt;
        if let Some(i) = self
            .store
            .iter()
            .rposition(|o| !o.seg.frame.is_copy() && seq_lt(rcv_nxt, o.seq))
        {
            let o = self.unstore(i);
            self.stats.ooo_dropped += 1;
            free(o.seg.frame);
        }
    }

    /// Keep a segment that arrived ahead of a gap; gives the frame back if there is no room
    /// (or nothing new in it).
    fn store_ooo(&mut self, seg: &Segment, frame: F, now: u64) -> Option<F> {
        let _ = now;
        let (seq, end) = (seg.seq, seg.seq.wrapping_add(seg.len() as u32));
        let covered = self
            .store
            .iter()
            .any(|o| seq_le(o.seq, seq) && seq_le(end, o.seq.wrapping_add(o.seg.len() as u32)));
        let copy = frame.is_copy();
        if covered || !(copy || self.radio < self.hard()) || !self.store_room(copy) {
            return Some(frame);
        }
        let at = self.store_pos(seq);
        self.store.insert(
            at,
            Stored {
                seq,
                fin: seg.has(FIN),
                seg: Seg {
                    frame,
                    start: seg.start as u16,
                    end: seg.end as u16,
                },
            },
        );
        self.radio += usize::from(!copy);
        self.stats.copied += u32::from(copy);
        self.last_ooo = seq;
        self.stats.ooo_kept += 1;
        None
    }

    /// What the store holds, where it can go: `rcv_nxt` over the segments it has reached (a
    /// gap filled: true), then those at the park's end into the park while it has room.
    fn settle(&mut self, now: u64, wake: &mut Wake, free: &mut impl FnMut(F)) -> bool {
        let mut filled = false;
        let mut i = 0;
        while i < self.store.len() {
            let o = &self.store[i];
            if seq_lt(self.rcv_nxt, o.seq) {
                break;
            }
            let (end, fin) = (o.seq.wrapping_add(o.seg.len() as u32), o.fin);
            if seq_lt(self.rcv_nxt, end) {
                let n = end.wrapping_sub(self.rcv_nxt);
                self.rcv_nxt = end;
                self.stats.bytes_in += n;
                filled = true;
            }
            if fin && end == self.rcv_nxt && !self.fin_in {
                self.on_fin(now, wake);
            }
            i += 1;
        }
        while let Some(o) = self.store.first() {
            let end = o.seq.wrapping_add(o.seg.len() as u32);
            if seq_le(end, self.park_end) {
                // (all of it is in the park already: it arrived again meanwhile)
                let o = self.unstore(0);
                free(o.seg.frame);
                continue;
            }
            if seq_lt(self.park_end, o.seq) || self.park.is_full() {
                break;
            }
            let mut o = self.store.remove(0);
            o.seg.start += self.park_end.wrapping_sub(o.seq) as u16;
            self.park_push(o.seg, wake);
        }
        filled
    }

    /// SACK blocks for what the store holds ahead of the gap: the block with the latest
    /// arrival first, then the two furthest ahead.
    fn sack_blocks(&self) -> ([(u32, u32); 3], u8) {
        // the store is in order: merge touching and overlapping ranges as they come
        let mut first: Option<(u32, u32)> = None;
        let mut rest = [(0u32, 0u32); 2];
        let mut n_rest = 0usize;
        let mut cur: Option<(u32, u32)> = None;
        let mut close = |b: (u32, u32)| {
            if seq_le(b.0, self.last_ooo) && seq_lt(self.last_ooo, b.1) {
                first = Some(b);
            } else {
                rest = [rest[1], b];
                n_rest += 1;
            }
        };
        for o in self.store.iter().filter(|o| seq_lt(self.rcv_nxt, o.seq)) {
            let (l, e) = (o.seq, o.seq.wrapping_add(o.seg.len() as u32));
            match cur {
                Some((cl, ce)) if seq_le(l, ce) => {
                    cur = Some((cl, if seq_lt(ce, e) { e } else { ce }));
                }
                Some(b) => {
                    close(b);
                    cur = Some((l, e));
                }
                None => cur = Some((l, e)),
            }
        }
        if let Some(b) = cur {
            close(b);
        }
        let mut out = [(0u32, 0u32); 3];
        let Some(f) = first else {
            return (out, 0);
        };
        out[0] = f;
        let n = n_rest.min(2);
        // (the furthest ahead first)
        for k in 0..n {
            out[1 + k] = rest[1 - k];
        }
        (out, 1 + n as u8)
    }

    fn enter_time_wait(&mut self, now: u64) -> State {
        self.time_wait_until = Some(now + 2_000);
        self.rto_at = None;
        State::TimeWait
    }

    fn input_syn_sent(
        &mut self,
        seg: &Segment,
        now: u64,
        wake: &mut Wake,
        free: &mut impl FnMut(F),
    ) {
        let ack_ok = seg.has(ACK) && seg.ack == self.iss.wrapping_add(1);
        if seg.has(RST) {
            if ack_ok {
                self.close_with(Some(Error::Refused), free);
                wake.writable = true;
                wake.readable = true;
            }
            return;
        }
        if !(seg.has(SYN) && ack_ok) {
            return;
        }
        self.rcv_nxt = seg.seq.wrapping_add(1);
        self.consumed = self.rcv_nxt;
        self.park_end = self.rcv_nxt;
        self.snd_una = seg.ack;
        if seq_lt(self.snd_nxt, self.snd_una) {
            self.snd_nxt = self.snd_una;
        }
        self.snd_wnd = u32::from(seg.window);
        self.snd_wl1 = seg.seq;
        self.snd_wl2 = seg.ack;
        match seg.wscale {
            Some(ws) => {
                self.snd_wscale = ws.min(14);
                self.rcv_wscale = self.cfg.wscale();
            }
            None => {
                self.snd_wscale = 0;
                self.rcv_wscale = 0;
            }
        }
        self.snd_mss = u32::from(seg.mss.unwrap_or(536).min(self.cfg.mss)).max(64);
        self.sack = seg.sack_ok;
        self.cwnd = self.cfg.init_cwnd * self.snd_mss;
        if let Some((s, t)) = self.rtt_probe.take() {
            if seq_le(s, seg.ack) {
                self.rtt_sample(now.saturating_sub(t));
            }
        }
        self.rto_at = None;
        self.state = State::Established;
        self.idle_since = now;
        self.ack_due = Some(now);
        self.adv_edge = self.rcv_nxt;
        wake.writable = true;
        wake.readable = true;
    }

    fn rtt_sample(&mut self, r: u64) {
        self.rtt_min = Some(self.rtt_min.map_or(r, |m| m.min(r)));
        // RFC 6298, in ms; G = 1 ms
        match self.srtt {
            None => {
                self.srtt = Some(r);
                self.rttvar = r / 2;
            }
            Some(srtt) => {
                let d = srtt.abs_diff(r);
                self.rttvar = (3 * self.rttvar + d) / 4;
                self.srtt = Some((7 * srtt + r) / 8);
            }
        }
        self.rto = (self.srtt.unwrap() + (4 * self.rttvar).max(1))
            .clamp(self.cfg.rto_min_ms, self.cfg.rto_max_ms);
    }

    fn flight(&self) -> u32 {
        self.snd_max.wrapping_sub(self.snd_una)
    }

    fn on_dupack(&mut self) {
        self.dupacks += 1;
        if self.in_recovery {
            self.cwnd += self.snd_mss;
        } else if self.dupacks == 3 && seq_lt(self.recover, self.snd_una) {
            // RFC 6582: fast retransmit, fast recovery
            self.ssthresh = (self.flight() / 2).max(2 * self.snd_mss);
            self.recover = self.snd_max;
            self.in_recovery = true;
            self.retx_now = true;
            self.cwnd = self.ssthresh + 3 * self.snd_mss;
            self.stats.fast_retransmits += 1;
        }
    }

    fn on_new_ack(&mut self, ack: u32, now: u64, wake: &mut Wake) {
        let acked = ack.wrapping_sub(self.snd_una);
        let data_acked = (acked as usize).min(self.sbuf.len());
        self.sbuf.drop_front(data_acked);
        self.snd_una = ack;
        if seq_lt(self.snd_nxt, self.snd_una) {
            self.snd_nxt = self.snd_una;
        }
        if let Some((s, t)) = self.rtt_probe {
            if seq_le(s, ack) {
                self.rtt_probe = None;
                self.rtt_sample(now.saturating_sub(t));
            }
        }
        if self.in_recovery {
            if seq_le(self.recover, ack) {
                self.cwnd = self.ssthresh.min(self.flight() + self.snd_mss);
                self.in_recovery = false;
                self.dupacks = 0;
            } else {
                // partial ACK: the next hole goes out at once
                self.retx_now = true;
                self.cwnd = self.cwnd.saturating_sub(acked).max(self.snd_mss) + self.snd_mss;
            }
        } else {
            self.dupacks = 0;
            if self.cwnd < self.ssthresh {
                self.cwnd += acked.min(self.snd_mss);
            } else {
                self.cwnd += (self.snd_mss * self.snd_mss / self.cwnd.max(1)).max(1);
            }
        }
        self.rto_at = if self.snd_una == self.snd_max {
            None
        } else {
            Some(now + self.rto)
        };
        self.idle_since = now;
        wake.writable = true;
        if self.fin_acked() {
            self.state = match self.state {
                State::FinWait1 => State::FinWait2,
                State::Closing => self.enter_time_wait(now),
                State::LastAck => {
                    self.rto_at = None;
                    State::Closed
                }
                s => s,
            };
        }
    }

    // -------------------------------------------------------------------------------------
    // the reader

    /// Copy parked data into `buf`. `Ok(0)`: the peer has closed and everything was read.
    pub fn recv(
        &mut self,
        buf: &mut [u8],
        now: u64,
        free: &mut impl FnMut(F),
    ) -> Result<usize, IoError> {
        if self.park.is_empty() {
            return self.recv_empty();
        }
        let mut n = 0;
        while n < buf.len() {
            let Some(s) = self.park.front_mut() else {
                break;
            };
            let take = (buf.len() - n).min(s.len());
            buf[n..n + take].copy_from_slice(&s.data()[..take]);
            s.start += take as u16;
            n += take;
            if s.is_empty() {
                let f = self.park.pop_front().unwrap().frame;
                self.radio -= usize::from(!f.is_copy());
                free(f);
            }
        }
        self.on_consumed(n as u32, now, free);
        Ok(n)
    }

    /// The next parked segment, the frame itself: no copy. Its payload counts as read.
    /// `Ok(None)`: the peer has closed and everything was read.
    pub fn recv_seg(
        &mut self,
        now: u64,
        free: &mut impl FnMut(F),
    ) -> Result<Option<Seg<F>>, IoError> {
        match self.park.pop_front() {
            Some(s) => {
                self.radio -= usize::from(!s.frame.is_copy());
                self.on_consumed(s.len() as u32, now, free);
                Ok(Some(s))
            }
            None => self.recv_empty().map(|_: usize| None),
        }
    }

    fn recv_empty(&self) -> Result<usize, IoError> {
        if self.fin_in {
            return Ok(0);
        }
        match (self.state, self.error) {
            (_, Some(e)) => Err(IoError::Failed(e)),
            (State::Closed, None) => Err(IoError::Closed),
            _ => Err(IoError::WouldBlock),
        }
    }

    fn on_consumed(&mut self, n: u32, now: u64, free: &mut impl FnMut(F)) {
        self.consumed = self.consumed.wrapping_add(n);
        if !self.store.is_empty() {
            // the park has room again: what waits in the store moves in
            if self.settle(now, &mut Wake::default(), free) {
                self.ack_due = Some(now);
            }
        }
        self.window_update(now);
    }

    /// A window update when the sender may be held back by the window.
    fn window_update(&mut self, now: u64) {
        let w = self.window();
        let edge = self.consumed.wrapping_add(w);
        let open = self.adv_edge.wrapping_sub(self.rcv_nxt);
        let grew = edge.wrapping_sub(self.adv_edge);
        if (grew as i32) > 0
            && (self.overflowed || (open < w / 2 && grew >= 2 * u32::from(self.cfg.mss)))
        {
            self.overflowed = false;
            self.ack_due = Some(now);
        }
    }

    /// Limits the window W to `limit` (`u32::MAX`: no limit): what is offered beyond what the
    /// reader has taken. The right edge announced never moves back; when it can move on by
    /// enough, a window update goes out. For a reader whose room varies (a call: the
    /// playout's).
    pub fn set_window(&mut self, limit: u32, now: u64) {
        if limit != self.limit {
            self.limit = limit;
            self.window_update(now);
        }
    }

    // -------------------------------------------------------------------------------------
    // the writer

    /// Queue data for sending; returns how much was taken.
    pub fn send(&mut self, data: &[u8], now: u64) -> Result<usize, IoError> {
        if let Some(e) = self.error {
            return Err(IoError::Failed(e));
        }
        match self.state {
            State::Established | State::CloseWait if !self.fin_queued => {}
            State::SynSent => return Err(IoError::WouldBlock),
            _ => return Err(IoError::Closed),
        }
        if self.sbuf.free() == 0 {
            return Err(IoError::WouldBlock);
        }
        if self.snd_una == self.snd_max && self.sbuf.is_empty() {
            self.idle_since = now;
        }
        Ok(self.sbuf.push(data))
    }

    /// Close this side: a FIN follows what was written.
    pub fn close(&mut self) {
        match self.state {
            State::SynSent => {
                self.state = State::Closed;
            }
            State::Established => {
                self.fin_queued = true;
                self.state = State::FinWait1;
            }
            State::CloseWait => {
                self.fin_queued = true;
                self.state = State::LastAck;
            }
            _ => {}
        }
    }

    /// Give up: a reset goes out (if the peer knows the connection) and the connection ends.
    pub fn abort(&mut self, free: &mut impl FnMut(F)) {
        if !matches!(self.state, State::Closed | State::TimeWait | State::SynSent) {
            self.rst_due = true;
        }
        self.close_with(Some(Error::Aborted), free);
    }

    // -------------------------------------------------------------------------------------
    // output

    /// The earliest moment a timer of this connection runs out.
    pub fn poll_at(&self) -> Option<u64> {
        let mut at: Option<u64> = None;
        let mut take = |t: Option<u64>| {
            if let Some(t) = t {
                at = Some(at.map_or(t, |a| a.min(t)));
            }
        };
        take(self.rto_at);
        take(self.persist_at);
        take(self.ack_due);
        take(self.time_wait_until);
        if self.waiting_for_peer() {
            take(Some(self.idle_since + self.cfg.user_timeout_ms));
        }
        at
    }

    fn waiting_for_peer(&self) -> bool {
        self.state == State::SynSent
            || (self.state != State::Closed
                && self.state != State::TimeWait
                && (self.snd_una != self.snd_max || !self.sbuf.is_empty()))
    }

    fn on_timers(&mut self, now: u64) {
        if self.waiting_for_peer() && now >= self.idle_since + self.cfg.user_timeout_ms {
            if self.state != State::SynSent {
                self.rst_due = true;
            }
            // (what is parked stays until the owner drains it: it frees frames outside its lock)
            self.state = State::Closed;
            self.error.get_or_insert(Error::TimedOut);
            self.rto_at = None;
            self.persist_at = None;
            self.ack_due = None;
            return;
        }
        if matches!(self.time_wait_until, Some(t) if now >= t) {
            self.time_wait_until = None;
            if self.state == State::TimeWait {
                self.state = State::Closed;
            }
        }
        if matches!(self.rto_at, Some(t) if now >= t) {
            self.stats.rtos += 1;
            self.rto = (self.rto * 2).min(self.cfg.rto_max_ms);
            self.rto_at = Some(now + self.rto);
            self.rtt_probe = None;
            if self.state == State::SynSent {
                self.snd_nxt = self.iss;
            } else {
                self.ssthresh = (self.flight() / 2).max(2 * self.snd_mss);
                self.cwnd = self.snd_mss;
                self.snd_nxt = self.snd_una;
                self.in_recovery = false;
                self.retx_now = false;
                self.dupacks = 0;
                self.recover = self.snd_max;
            }
        }
        if matches!(self.persist_at, Some(t) if now >= t) {
            self.persist_at = None;
            self.force_one = true;
        }
    }

    /// Frames parked in a connection that has ended: to be freed by the owner.
    pub fn drain(&mut self, free: &mut impl FnMut(F)) {
        while let Some(s) = self.park.pop_front() {
            free(s.frame);
        }
        for o in self.store.drain(..) {
            free(o.seg.frame);
        }
        self.radio = 0;
    }

    /// The next segment to send, written into `out` (IPv4 header first); its length — never
    /// more than 40 B + [`Config::mss`] (options included), so `out` of that size always takes
    /// it. Call until `None` while the link can take frames; timers are looked at too.
    pub fn poll_output(&mut self, now: u64, out: &mut [u8], ip_id: u16) -> Option<usize> {
        self.on_timers(now);
        if self.rst_due {
            self.rst_due = false;
            return Some(self.emit(out, ip_id, self.snd_nxt, RST | ACK, 0, None));
        }
        match self.state {
            State::Closed => return None,
            State::SynSent => {
                if self.snd_nxt != self.iss {
                    return None;
                }
                self.snd_nxt = self.iss.wrapping_add(1);
                self.snd_max = self.snd_nxt;
                if self.rto_at.is_none() {
                    self.rto_at = Some(now + self.rto);
                }
                if self.stats.rtos == 0 {
                    self.rtt_probe = Some((self.snd_nxt, now));
                }
                let w = self.cfg.window.min(0xffff) as u16;
                let h = Header {
                    src: self.local.0,
                    dst: self.remote.0,
                    src_port: self.local.1,
                    dst_port: self.remote.1,
                    seq: self.iss,
                    ack: 0,
                    flags: SYN,
                    window: w,
                    syn_opts: Some((self.cfg.mss, self.cfg.wscale())),
                    sack: [(0, 0); 3],
                    n_sack: 0,
                };
                self.stats.segs_out += 1;
                return Some(h.write(out, 0, ip_id));
            }
            _ => {}
        }
        if self.retx_now {
            self.retx_now = false;
            let avail = self.data_end().wrapping_sub(self.snd_una);
            let n = avail.min(self.snd_mss);
            if n > 0 {
                self.stats.retransmits += 1;
                return Some(self.emit_data(now, out, ip_id, self.snd_una, n));
            }
        }
        if let Some(n) = self.emit_new(now, out, ip_id) {
            return Some(n);
        }
        if matches!(self.ack_due, Some(t) if now >= t) {
            self.stats.acks_out += 1;
            return Some(self.emit(out, ip_id, self.snd_nxt, ACK, 0, None));
        }
        None
    }

    fn emit_new(&mut self, now: u64, out: &mut [u8], ip_id: u16) -> Option<usize> {
        if !matches!(
            self.state,
            State::Established
                | State::CloseWait
                | State::FinWait1
                | State::LastAck
                | State::Closing
        ) {
            return None;
        }
        let data_end = self.data_end();
        if seq_lt(self.snd_nxt, data_end) {
            let in_flight = self.snd_nxt.wrapping_sub(self.snd_una);
            let wnd = self.cwnd.min(self.snd_wnd);
            let mut room = wnd.saturating_sub(in_flight);
            if room == 0 && self.force_one {
                room = 1;
            }
            let n = data_end
                .wrapping_sub(self.snd_nxt)
                .min(room)
                .min(self.snd_mss);
            if n > 0 {
                self.force_one = false;
                let seq = self.snd_nxt;
                if seq_lt(seq, self.snd_max) {
                    self.stats.retransmits += 1;
                }
                return Some(self.emit_data(now, out, ip_id, seq, n));
            }
            if self.snd_wnd == 0 && in_flight == 0 && self.persist_at.is_none() {
                self.persist_at = Some(now + self.rto);
            }
            return None;
        }
        if self.fin_queued && self.snd_nxt == data_end {
            self.fin_seq = Some(data_end);
            let seq = self.snd_nxt;
            self.snd_nxt = data_end.wrapping_add(1);
            if seq_lt(self.snd_max, self.snd_nxt) {
                self.snd_max = self.snd_nxt;
            }
            if self.rto_at.is_none() {
                self.rto_at = Some(now + self.rto);
            }
            return Some(self.emit(out, ip_id, seq, FIN | ACK, 0, None));
        }
        None
    }

    fn emit_data(&mut self, now: u64, out: &mut [u8], ip_id: u16, seq: u32, n: u32) -> usize {
        // the options come out of the segment's room (RFC 6691): with SACK blocks the header
        // grows by up to 28 B, and header + data stay within 40 B + the MSS (the IP MTU) —
        // for every caller: new data, retransmissions, the window probe
        let n = n.min(self.snd_mss - self.opts_len());
        let off = seq.wrapping_sub(self.snd_una) as usize;
        let end = seq.wrapping_add(n);
        let push = if end == self.data_end() { PSH } else { 0 };
        // new data (not a retransmission): time it unless something is timed already
        if self.rtt_probe.is_none() && seq_le(self.snd_max, seq) {
            self.rtt_probe = Some((end, now));
        }
        if seq == self.snd_nxt {
            self.snd_nxt = end;
        }
        if seq_lt(self.snd_max, end) {
            if self.snd_una == self.snd_max {
                self.idle_since = now;
            }
            self.snd_max = end;
        }
        if self.rto_at.is_none() {
            self.rto_at = Some(now + self.rto);
        }
        self.emit(out, ip_id, seq, ACK | push, n as usize, Some(off))
    }

    /// The TCP options a segment other than a SYN carries now (SACK blocks), bytes.
    fn opts_len(&self) -> u32 {
        if self.sack && self.has_ahead() {
            4 + 8 * u32::from(self.sack_blocks().1)
        } else {
            0
        }
    }

    /// Write one segment; `data_off`: where in the send buffer its payload starts.
    fn emit(
        &mut self,
        out: &mut [u8],
        ip_id: u16,
        seq: u32,
        flags: u8,
        n: usize,
        data_off: Option<usize>,
    ) -> usize {
        let wnd = self.rcv_wnd();
        let field = (wnd >> self.rcv_wscale).min(0xffff);
        self.adv_edge = self.rcv_nxt.wrapping_add(field << self.rcv_wscale);
        let h = Header {
            src: self.local.0,
            dst: self.remote.0,
            src_port: self.local.1,
            dst_port: self.remote.1,
            seq,
            ack: self.rcv_nxt,
            flags,
            window: field as u16,
            syn_opts: None,
            sack: [(0, 0); 3],
            n_sack: 0,
        };
        let mut h = h;
        if self.sack && self.has_ahead() {
            (h.sack, h.n_sack) = self.sack_blocks();
        }
        let hl = h.len();
        if let Some(off) = data_off {
            self.sbuf.copy_out(off, &mut out[hl..hl + n]);
        }
        self.ack_due = None;
        self.segs_unacked = 0;
        self.stats.segs_out += 1;
        h.write(out, n, ip_id)
    }
}
