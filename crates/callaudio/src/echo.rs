//! Echo control of full-duplex boards, in the audio task: the microphone's block and what the
//! speaker played at the same moments (the reference, `MicStream::read_with_ref`), before
//! anything of the block goes to the uplink.
//!
//! Two stages ([`Echo::process`]):
//!
//! * **The echo canceller** (`audiokit::aec`: an adaptive filter of the speaker-to-microphone
//!   path and a residual echo suppressor) takes the echo out of every block of 128 samples at
//!   16 kHz. Its filter is kept from call to call (it lives as long as the audio task), so a
//!   call starts with what the last one learnt.
//! * **The level gate** ([`EchoGate`]) behind it, always: while the speaker's echo could be
//!   what is left in the block, the block goes on as the room's noise (comfort noise at the
//!   level the microphone has while nothing plays), unless it is clearly louder than
//!   the loudest residue the speaker can have left. Once the canceller has adapted to the
//!   echo path, that residue is the canceller's own estimate: its echo estimate (the reference
//!   through its filter) times its leak (how much of that estimate it still finds in its
//!   output, by a regression on the estimate), both untouched by the user's voice; a user
//!   talking over the bot at a normal voice gets through. Before that (a start, a reset of the
//!   canceller), the reference's envelope times a coupling learnt from what passes the gate
//!   while it is shut ([`FALL_FAST_DB_S`] while the canceller has adapted). Blocks the
//!   canceller cannot take (another rate, a short block at the end of a recording) go through
//!   the gate alone. A sound over the threshold is weighed for 96 ms (with short dips) before
//!   the gate opens; meanwhile it waits in a look-ahead of 240 ms and then goes out whole, or
//!   as comfort noise if it was not a voice ([`Echo::push`] / [`Echo::pop`]).
//!
//! Why not the learnt coupling throughout (measured on the Waveshare board):
//! it rises at once to whatever a shut block holds beyond
//! the room. A voice over the bot is shut for the first 120 ms and at every quieter moment
//! below the threshold, so the coupling rose to the voice itself and the threshold to 10 dB
//! above it: the voice kept itself out until the bot paused.
//!
//! Why the gate stays after the canceller has adapted (measured on the Waveshare board):
//! the canceller and its suppressor leave the bot's echo at
//! the room's noise, but in uneven frames, some far quieter than the room. The uplink's level
//! control takes the quietest frames for the noise floor, raises its gain up to +30 dB, and
//! lifted that residue to −35 dBFS: the session's barge-in detector and a server's voice
//! detector took it for the user.
//!
//! The bot then never hears itself (the server's voice detector would take its own voice for
//! the user and cut it off), and a user's voice gets through: the call's barge-in follows.

use alloc::boxed::Box;
use core::sync::atomic::{AtomicPtr, Ordering::Relaxed};

use audiokit::{
    aec::{self, Aec, AecConfig, AecStats},
    level::{db_to_ratio, rms},
};

/// Where the canceller's storage comes from: `f32`s, zeroed. A device gives internal RAM here
/// ([`set_storage`]); the default is the global allocator.
static STORAGE: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Make the canceller's storage (`len` zeroed `f32`s, about 30 kB) with `alloc` instead of the
/// global allocator: it is read several times per 8 ms block, so a device puts it in internal
/// RAM. Call before the audio task starts.
pub fn set_storage(alloc: fn(usize) -> Box<[f32]>) {
    STORAGE.store(alloc as *mut (), Relaxed);
}

fn storage(len: usize) -> Box<[f32]> {
    let p = STORAGE.load(Relaxed);
    if p.is_null() {
        alloc::vec![0.0f32; len].into_boxed_slice()
    } else {
        // SAFETY: only `set_storage` stores here, a `fn(usize) -> Box<[f32]>`
        let f: fn(usize) -> Box<[f32]> = unsafe { core::mem::transmute(p) };
        f(len)
    }
}

/// The echo control of one microphone rate; it lives as long as the audio task, so that what
/// it learned about the room carries over from call to call.
///
/// Blocks go in with [`Echo::push`] and come out with [`Echo::pop`], in order and as many as
/// went in. While the gate weighs whether a block over its threshold is the user (see
/// [`EchoGate::decide`]), that block and the ones after it wait in a look-ahead ring of
/// [`LOOKAHEAD_BLOCKS`]: once the gate opens they go out as they were heard, the start of the
/// user's first word included; if it does not, they go out as comfort noise. Nothing waits
/// otherwise, and nothing waits longer than the ring (240 ms).
pub struct Echo {
    gate: EchoGate,
    /// At [`aec::RATE`] only.
    aec: Option<Aec<Box<[f32]>>>,
    /// What the canceller has cost: blocks, microseconds in all, the most for one block.
    blocks: u32,
    us_total: u64,
    us_max: u32,
    /// The look-ahead ring: `len` blocks from `head`, of which the first `ready` are decided.
    ring: Box<[Slot]>,
    head: usize,
    len: usize,
    ready: usize,
    /// The gate's last transitions, for the call's record ([`Echo::take_events`]).
    events: [Option<GateEvent>; 4],
}

/// Hardware bring-up: a copy of what the gate is given (the canceller's output), for the
/// firmware's `duplex` bench: it compares that with what goes to the uplink.
#[cfg(feature = "bringup")]
pub mod pregate {
    use alloc::vec::Vec;
    use core::cell::RefCell;
    use embassy_sync::blocking_mutex::Mutex;

    static BUF: Mutex<embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex, RefCell<Option<Vec<i16>>>> = Mutex::new(RefCell::new(None));

    /// Record the next `samples` samples. False: no memory.
    pub fn arm(samples: usize) -> bool {
        let mut v = Vec::new();
        if v.try_reserve_exact(samples).is_err() {
            return false;
        }
        BUF.lock(|b| *b.borrow_mut() = Some(v));
        true
    }

    /// Samples recorded so far.
    pub fn len() -> usize {
        BUF.lock(|b| b.borrow().as_ref().map_or(0, |v| v.len()))
    }

    /// End the recording and take it.
    pub fn take() -> Vec<i16> {
        BUF.lock(|b| b.borrow_mut().take()).unwrap_or_default()
    }

    pub(super) fn feed(pcm: &[i16]) {
        BUF.lock(|b| {
            if let Some(v) = b.borrow_mut().as_mut() {
                let room = v.capacity() - v.len();
                v.extend_from_slice(&pcm[..pcm.len().min(room)]);
            }
        });
    }
}

/// Blocks of 8 ms the gate may hold back while it decides (240 ms: 7.7 kB).
pub const LOOKAHEAD_BLOCKS: usize = 30;

#[derive(Clone, Copy)]
struct Slot {
    data: [i16; aec::BLOCK],
    len: u8,
    passed: bool,
}

const EMPTY_SLOT: Slot = Slot {
    data: [0; aec::BLOCK],
    len: 0,
    passed: false,
};

/// A transition of the gate while the speaker can be heard (the call's record notes them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateEvent {
    /// It opened for a voice; `held_ms` of it had waited in the look-ahead and went out too.
    Open { held_ms: u16 },
    /// What it weighed was not a voice: `over_ms` above the threshold went out as comfort
    /// noise (only noted from 48 ms on).
    Reject { over_ms: u16 },
    /// It shut again after the voice.
    Shut,
}

impl Echo {
    /// For blocks at `rate` Hz.
    pub fn new(rate: u32) -> Self {
        let aec = (rate == aec::RATE).then(|| {
            let cfg = AecConfig::default();
            Aec::new(cfg, storage(Aec::<Box<[f32]>>::storage_len(&cfg)))
        });
        Self {
            gate: EchoGate::new(rate),
            aec,
            blocks: 0,
            us_total: 0,
            us_max: 0,
            ring: alloc::vec![EMPTY_SLOT; LOOKAHEAD_BLOCKS].into_boxed_slice(),
            head: 0,
            len: 0,
            ready: 0,
            events: [None; 4],
        }
    }

    /// The rate it works at.
    pub fn rate(&self) -> u32 {
        self.gate.rate
    }

    /// One block: what the microphone heard and what the speaker played while it did, sample
    /// for sample (`reference` as long as `mic`). What may go to the uplink comes out of
    /// [`Self::pop`]. Blocks longer than the ring's ([`aec::BLOCK`]) are taken in pieces.
    pub fn push(&mut self, mic: &[i16], reference: &[i16]) {
        for (k, m) in mic.chunks(aec::BLOCK).enumerate() {
            let r = reference.get(k * aec::BLOCK..).unwrap_or(&[]);
            self.push_block(m, &r[..r.len().min(m.len())]);
        }
    }

    fn push_block(&mut self, mic: &[i16], reference: &[i16]) {
        if self.len == self.ring.len() {
            if self.ready == 0 {
                // the oldest block waited as long as it may: comfort noise (the gate goes on
                // weighing the rest)
                let at = self.head;
                self.resolve(at, false);
                self.ready = 1;
            } else {
                // (nobody took what was ready: the oldest is lost)
                self.head = (self.head + 1) % self.ring.len();
                self.len -= 1;
                self.ready -= 1;
            }
        }
        let at = (self.head + self.len) % self.ring.len();
        let slot = &mut self.ring[at];
        slot.len = mic.len() as u8;
        let block = &mut slot.data[..mic.len()];
        block.copy_from_slice(mic);
        let aec = self
            .aec
            .as_mut()
            .filter(|_| mic.len() == aec::BLOCK && reference.len() >= aec::BLOCK);
        if let Some(aec) = aec {
            // (the room is heard on the microphone itself: the canceller's suppressor dips
            // below it for a moment after the bot stops)
            self.gate.hear_room(f32::from(rms(block)));
            let t0 = embassy_time::Instant::now();
            let mut out = [0i16; aec::BLOCK];
            aec.process(block, &reference[..aec::BLOCK], &mut out);
            block.copy_from_slice(&out);
            let us = t0.elapsed().as_micros() as u32;
            self.blocks = self.blocks.wrapping_add(1);
            self.us_total += u64::from(us);
            self.us_max = self.us_max.max(us);
            let st = aec.stats();
            self.gate.learn_fast(st.adapted);
            // Once the canceller has adapted and trusts its filter, it says itself how much
            // echo its output can still hold: its echo estimate (from the reference) times its
            // leak (a regression on that estimate). Neither moves when the user talks.
            if st.adapted && st.leak_db <= TRUST_LEAK_DB {
                self.gate
                    .predict(st.echo_rms * db_to_ratio(st.leak_db.max(LEAK_FLOOR_DB)));
            }
        }
        #[cfg(feature = "bringup")]
        pregate::feed(block);
        let verdict = self.gate.decide(block, reference);
        self.len += 1;
        if let Some(mut e) = self.gate.event {
            if let GateEvent::Open { held_ms } = &mut e {
                let held: usize = (self.ready..self.len - 1)
                    .map(|k| usize::from(self.ring[(self.head + k) % self.ring.len()].len))
                    .sum();
                *held_ms = (held * 1000 / self.gate.rate as usize) as u16;
            }
            self.note(e);
        }
        if verdict == Verdict::Hold {
            return;
        }
        // this block, and all that waited before it, are decided the same way
        for k in self.ready..self.len {
            let at = (self.head + k) % self.ring.len();
            self.resolve(at, verdict == Verdict::Pass);
        }
        self.ready = self.len;
    }

    fn resolve(&mut self, at: usize, pass: bool) {
        let slot = &mut self.ring[at];
        slot.passed = pass;
        if !pass {
            self.gate.shut(&mut slot.data[..usize::from(slot.len)]);
        }
    }

    fn note(&mut self, e: GateEvent) {
        if let Some(free) = self.events.iter_mut().find(|e| e.is_none()) {
            *free = Some(e);
        }
    }

    /// The gate's transitions since the last call, oldest first.
    pub fn take_events(&mut self) -> impl Iterator<Item = GateEvent> {
        let events = core::mem::take(&mut self.events);
        events.into_iter().flatten()
    }

    /// The next block that may go to the uplink, into `out` (at least [`aec::BLOCK`] long):
    /// its length, and whether it passed the gate (else it is comfort noise).
    pub fn pop(&mut self, out: &mut [i16]) -> Option<(usize, bool)> {
        if self.ready == 0 {
            return None;
        }
        let slot = &self.ring[self.head];
        let n = usize::from(slot.len);
        out[..n].copy_from_slice(&slot.data[..n]);
        self.head = (self.head + 1) % self.ring.len();
        self.len -= 1;
        self.ready -= 1;
        Some((n, slot.passed))
    }

    /// Blocks in the ring: decided and not taken yet, and held back.
    pub fn queued(&self) -> (usize, usize) {
        (self.ready, self.len - self.ready)
    }

    /// Forgets the blocks in the ring and what the gate was weighing (a recording ends or
    /// begins).
    pub fn purge(&mut self) {
        self.len = 0;
        self.ready = 0;
        self.gate.over_ms = 0;
        self.gate.dip_ms = 0;
        self.events = [None; 4];
    }

    /// The gate, for the log and the tests.
    pub fn gate(&self) -> &EchoGate {
        &self.gate
    }

    /// The canceller's numbers (`None` at a rate it does not run at).
    pub fn canceller(&self) -> Option<AecStats> {
        self.aec.as_ref().map(|a| a.stats())
    }

    /// The canceller's cost: blocks so far, the average and the most microseconds per block.
    pub fn cost(&self) -> (u32, u32, u32) {
        let avg = self.us_total / u64::from(self.blocks.max(1));
        (self.blocks, avg as u32, self.us_max)
    }
}

/// Echo at the microphone relative to the reference, assumed before anything was learned:
/// pessimistic (a loud speaker next to a microphone with a high gain), so that the first
/// reply of the first call cannot open the gate with its own echo. Learnt down from there
/// while the bot speaks (3 dB a second: the first ten seconds of the bot's speech after a
/// start); until then a voice barge-in needs a very loud voice. The board's bring-up
/// measures the real coupling; this is set from it.
/// An echo more than this plus [`MARGIN_DB`] above the reference (+30 dB: a microphone that
/// clips on every word of the bot) would open the gate.
pub const INITIAL_COUPLING_DB: f32 = 20.0;
/// How far the microphone must be above the expected echo to count as the user.
pub const MARGIN_DB: f32 = 10.0;
/// ... and for how long in all before the gate opens. A voice is not above the threshold all
/// the time (syllables, the bot's louder moments): dips of up to [`DIP_MS`] in between do not
/// count against it, and what was heard meanwhile waits in [`Echo`]'s look-ahead: the gate
/// opens without losing the start of the word. (Measured on the board's echo path,
/// `tests/echo.rs`: at 80 ms the bot's own residue opened the gate 4 times in 16 runs of 40 s;
/// from 96 ms never. At 104 ms a recorded voice at −40 dBFS lost its first word at volume 63.
/// It was 120 ms in a row before, which lost 112 ms of every word and all of it at −35 dBFS.)
pub const OPEN_AFTER_MS: u32 = 96;
/// The longest dip below the threshold inside what the gate is weighing; a longer one ends it
/// (what was over the threshold was not a voice).
pub const DIP_MS: u32 = 48;
/// Once open, the gate stays open this long after the microphone was last above the
/// threshold (the gaps between words).
pub const HANGOVER_MS: u32 = 300;
/// An expected echo below this RMS is inaudible next to a room's noise: the gate is open
/// without a wait.
pub const ECHO_INAUDIBLE: f32 = 30.0;
/// The reference's level is held this long after a peak (the room rings on) ...
const HOLD_MS: u32 = 100;
/// ... then falls by this factor per millisecond (20 dB in about 150 ms).
const DECAY_PER_MS: f32 = 0.985;
/// How fast the learned coupling falls, in dB per second (it rises at once).
const FALL_DB_S: f32 = 3.0;
/// ... while an adapted echo canceller is in front of the gate: its residue follows the echo
/// path by itself, and a voice barge-in works once the gate has learnt it (from the pessimistic
/// start, within the bot's first second after a start: at 15 dB a second a short phrase over its
/// first words was never heard where the microphone hardly hears the speaker).
pub const FALL_FAST_DB_S: f32 = 60.0;
/// The quietest 8 ms blocks of a steady noise are about 3 dB below its RMS (measured on the
/// board: comfort noise at the minimum was 3.5 dB quieter than the room, and the step when
/// the gate opened was enough for the barge-in detector): the room is the minimum times this.
const ROOM_BIAS: f32 = 1.41;
/// How fast the room's level rises towards a louder block, per millisecond (about 30 s; it
/// falls at once).
const ROOM_RISE: f32 = 0.000_033;
/// When nothing plays any more, what passes after the gate was shut fades in from the comfort
/// noise over this long (equal power); a voice clearly above the room ends the fade within
/// three blocks, and after the gate opened for a voice there is no fade at all. Switched at once, the real room coming back in the bot's pauses (1–4 dB
/// louder than the comfort noise, and not white: this microphone hears mostly low
/// frequencies) set off the session's barge-in detector, which cuts the bot: 20 of 49 W1
/// recordings replayed; 1 with a 400 ms fade, none with 600 ms or 800 ms.
pub const FADE_MS: u32 = 600;
/// A microphone block quieter than this (RMS, −84 dBFS) is silence, not the room.
const SILENT_RMS: f32 = 2.0;
/// A reference quieter than this teaches nothing about the coupling.
const LEARN_MIN: f32 = 300.0;
/// The canceller's own estimate of what it leaves replaces the learnt coupling while its leak
/// (residual echo over echo: the filter's own regression on its echo estimate) is at most
/// this: it has adapted to this echo path. (On the ePaper-1.54 the leak stops at −7 to −9.5 dB
/// after the first word when the user talks over it. With −10 dB here, 8 of 12 callers who began
/// with the bot's first answer after a start were never heard; with −3 dB all were, and in 47
/// calls the bot never cut itself off. At 0 dB it does, see `tests/echo.rs`.)
pub const TRUST_LEAK_DB: f32 = -3.0;
/// The least residue assumed relative to the canceller's echo estimate, however low its leak:
/// with [`MARGIN_DB`] on top, a voice must be within 10 dB of the echo the canceller estimates
/// (the board's speaker at DAC −10 dB, distorting, left 8–11 dB of its echo linear).
pub const LEAK_FLOOR_DB: f32 = -20.0;

/// The level gate. Every threshold is relative to the reference: nothing the speaker plays,
/// however loud, opens it by its echo alone, while the echo's level is within the learned
/// coupling plus [`MARGIN_DB`]. About 40 bytes.
#[derive(Debug, Clone)]
pub struct EchoGate {
    rate: u32,
    /// Envelope of the reference's RMS (peak hold, then decay).
    env: f32,
    hold_ms: u32,
    /// Echo at the microphone relative to the reference, dB (learned while the gate is shut).
    coupling_db: f32,
    /// Milliseconds above the threshold in what the gate is weighing (0: nothing).
    over_ms: u32,
    /// ... and below it since it was last above.
    dip_ms: u32,
    /// Open for a voice (not because nothing plays).
    voice: bool,
    /// The last block's transition, if it made one.
    event: Option<GateEvent>,
    /// Open for this many more milliseconds.
    open_ms: u32,
    /// Blocks shut so far (for the log).
    shut_blocks: u32,
    /// The room's level at the microphone (RMS), learnt while no echo can be heard: what a
    /// shut block is filled with (comfort noise), so that what comes after the gate (the
    /// uplink's level control, the voice detectors) hears one continuous room and not a
    /// sound starting out of digital silence each time the gate opens. Falls at once, rises
    /// over about 30 s (a voice does not become the room).
    room: f32,
    /// The microphone's level in front of the canceller, for the room (see `hear_room`).
    raw: Option<f32>,
    seed: u32,
    /// Milliseconds into the fade from comfort noise to what passes (see [`FADE_MS`]).
    fade_ms: u32,
    /// The coupling falls at [`FALL_FAST_DB_S`] (see [`Self::learn_fast`]).
    fast: bool,
    /// The residue the canceller in front predicts for the next block (see [`Self::predict`]).
    predicted: Option<f32>,
    /// Envelope of that prediction (peak hold, then decay, as the reference's).
    res_env: f32,
    res_hold_ms: u32,
    /// The last block's threshold followed the canceller's prediction.
    followed: bool,
}

/// `env` follows `x` up at once, holds a peak for [`HOLD_MS`], then decays.
fn envelope(env: &mut f32, hold_ms: &mut u32, x: f32, ms: u32) {
    if x >= *env {
        *env = x;
        *hold_ms = HOLD_MS;
    } else if *hold_ms > ms {
        *hold_ms -= ms;
    } else {
        *hold_ms = 0;
        *env = (*env * libm::powf(DECAY_PER_MS, ms as f32)).max(x);
    }
}

impl EchoGate {
    /// A gate for blocks at `rate` Hz.
    pub fn new(rate: u32) -> Self {
        Self {
            rate: rate.max(1),
            env: 0.0,
            hold_ms: 0,
            coupling_db: INITIAL_COUPLING_DB,
            over_ms: 0,
            dip_ms: 0,
            voice: false,
            event: None,
            open_ms: 0,
            shut_blocks: 0,
            fast: false,
            room: 0.0,
            raw: None,
            seed: 0x2545_F491,
            fade_ms: FADE_MS,
            predicted: None,
            res_env: 0.0,
            res_hold_ms: 0,
            followed: false,
        }
    }

    /// The level the microphone had for the next block before anything in front of the gate
    /// (a canceller) worked on it: the room is learnt from that.
    pub fn hear_room(&mut self, rms: f32) {
        self.raw = Some(rms);
    }

    /// The echo the canceller in front leaves in the next block, by its own estimate (RMS):
    /// the gate's threshold follows it instead of the learnt coupling, for that block, and
    /// the coupling is not learnt from it.
    pub fn predict(&mut self, residue: f32) {
        self.predicted = Some(residue);
    }

    /// Whether the last block's threshold followed the canceller's estimate ([`Self::predict`])
    /// rather than the learnt coupling.
    pub fn follows_canceller(&self) -> bool {
        self.followed
    }

    /// Learn a lower coupling faster: what is in front of the gate is an adapted canceller.
    pub fn learn_fast(&mut self, on: bool) {
        self.fast = on;
    }

    /// The echo it expects at the microphone now (RMS).
    pub fn expected_echo(&self) -> f32 {
        self.env * db_to_ratio(self.coupling_db)
    }

    /// The learned coupling, dB.
    pub fn coupling_db(&self) -> f32 {
        self.coupling_db
    }

    /// The room's level the gate fills shut blocks with (RMS).
    pub fn room(&self) -> f32 {
        self.room * ROOM_BIAS
    }

    /// Blocks that went on as silence so far.
    pub fn shut_blocks(&self) -> u32 {
        self.shut_blocks
    }

    /// Comfort noise at the room's level (uniform: RMS = amplitude / sqrt 3).
    fn comfort(&mut self, out: &mut [i16]) {
        let amp = (self.room() * 1.732) as i32;
        for s in out.iter_mut() {
            self.seed ^= self.seed << 13;
            self.seed ^= self.seed >> 17;
            self.seed ^= self.seed << 5;
            *s = if amp > 0 {
                ((self.seed % (2 * amp as u32 + 1)) as i32 - amp) as i16
            } else {
                0
            };
        }
    }

    /// After the gate was shut, what passes fades in from comfort noise over [`FADE_MS`]; for
    /// a `voice` (a block clearly above the room) the rest of the fade takes three blocks.
    fn fade_in(&mut self, mic: &mut [i16], ms: u32, voice: bool) {
        if self.fade_ms >= FADE_MS {
            return;
        }
        let ms = if voice {
            ms.max((FADE_MS - self.fade_ms).div_ceil(3))
        } else {
            ms
        };
        let per_sample = ms as f32 / mic.len().max(1) as f32;
        let mut cn = [0i16; 128];
        for (k, part) in mic.chunks_mut(cn.len()).enumerate() {
            let cn = &mut cn[..part.len()];
            self.comfort(cn);
            for (i, (m, c)) in part.iter_mut().zip(cn.iter()).enumerate() {
                let t = self.fade_ms as f32 + (k * 128 + i) as f32 * per_sample;
                // (equal power: the two are uncorrelated, a linear fade dips 3 dB half-way,
                // and the rise after the dip looked like an onset)
                let a = (t / FADE_MS as f32).min(1.0) * core::f32::consts::FRAC_PI_2;
                *m = (libm::sinf(a) * f32::from(*m) + libm::cosf(a) * f32::from(*c)) as i16;
            }
        }
        self.fade_ms += ms;
    }

    /// One block without a look-ahead: returns whether it passed; a block that does not pass
    /// (also one the gate is still weighing) is replaced by comfort noise.
    pub fn process(&mut self, mic: &mut [i16], reference: &[i16]) -> bool {
        match self.decide(mic, reference) {
            Verdict::Pass => true,
            Verdict::Hold | Verdict::Shut => {
                self.shut(mic);
                false
            }
        }
    }

    /// Comfort noise in place of a block that does not pass; what passes next fades in.
    pub fn shut(&mut self, mic: &mut [i16]) {
        self.comfort(mic);
        self.fade_ms = 0;
        self.shut_blocks += 1;
    }

    /// One block: whether it passes (a block that passes may have been faded in), does not
    /// ([`Self::shut`] it), or is still being weighed — the verdict of a later block is then
    /// that of this one as well.
    pub fn decide(&mut self, mic: &mut [i16], reference: &[i16]) -> Verdict {
        self.event = None;
        if mic.is_empty() {
            return Verdict::Pass;
        }
        let ms = ((mic.len() as u32 * 1000) / self.rate).max(1);
        // the reference's envelope: what echo can be in the room now
        let r = f32::from(rms(&reference[..reference.len().min(mic.len())]));
        envelope(&mut self.env, &mut self.hold_ms, r, ms);
        // What the speaker can have left in the block: by the canceller's own estimate when it
        // gives one, else the reference's envelope times the learnt coupling
        let predicted = self.predicted.take();
        self.followed = predicted.is_some();
        let echo = match predicted {
            Some(p) => {
                envelope(&mut self.res_env, &mut self.res_hold_ms, p, ms);
                self.res_env
            }
            None => {
                self.res_env = 0.0;
                self.expected_echo()
            }
        };
        let level = f32::from(rms(mic));
        let heard = self.raw.take().unwrap_or(level);
        // The room's level: the quietest of what is heard while nothing has been played for a
        // moment, rising only slowly (a voice must not become the room: comfort noise as loud
        // as a voice would be taken for one; a little too quiet only shows as a small step when
        // the gate opens). Not tied to the expected echo: before anything is learnt (the first
        // call after a start) the pessimistic coupling makes the reference's few LSBs of noise
        // look audible, and the room stayed unknown: shut blocks were digital silence, and the
        // room coming back in the bot's next pause looked like speech to the session's barge-in
        // detector (W1). Near-silence (a muted microphone starting) is not the room.
        if self.env < ECHO_INAUDIBLE && heard >= SILENT_RMS {
            if heard < self.room || self.room == 0.0 {
                self.room = heard;
            } else {
                self.room += (heard - self.room) * (ROOM_RISE * ms as f32).min(1.0);
            }
        }
        let voice_level = self.room() * db_to_ratio(MARGIN_DB);
        // Nothing can be heard of the speaker: the expected echo is inaudible and nothing has
        // been played for a moment (a residue learnt far below the room must not let the
        // canceller's uneven output through while the bot speaks)
        if echo < ECHO_INAUDIBLE && self.env < ECHO_INAUDIBLE {
            if self.over_ms > 0 || self.voice {
                // a voice that was being heard (or weighed: it goes out now) goes on as it is
                self.fade_ms = FADE_MS;
            }
            self.over_ms = 0;
            self.dip_ms = 0;
            self.open_ms = 0;
            self.voice = false;
            self.fade_in(mic, ms, level > voice_level);
            return Verdict::Pass;
        }
        // A voice must stand out from what the speaker leaves (the learnt residue) and from
        // the room
        let threshold = echo.max(self.room()) * db_to_ratio(MARGIN_DB);
        if level > threshold {
            self.over_ms += ms;
            self.dip_ms = 0;
            if self.open_ms > 0 || self.over_ms >= OPEN_AFTER_MS {
                // (a voice: what passes from here is not faded in, also when the bot stops)
                if !self.voice {
                    self.event = Some(GateEvent::Open { held_ms: 0 });
                }
                self.open_ms = HANGOVER_MS;
                self.voice = true;
                self.fade_ms = FADE_MS;
            }
        } else if self.over_ms > 0 && self.open_ms == 0 {
            // a dip in what is being weighed: too long a one, and it was not a voice
            self.dip_ms += ms;
            if self.dip_ms > DIP_MS {
                if self.over_ms >= 48 {
                    self.event = Some(GateEvent::Reject {
                        over_ms: self.over_ms as u16,
                    });
                }
                self.over_ms = 0;
                self.dip_ms = 0;
            }
        } else if self.open_ms == 0 && !self.followed && r >= LEARN_MIN && r >= self.env * 0.5 {
            // Shut, and nothing over the threshold: what is heard is echo and the room. Learnt
            // where the reference is steady (near its envelope), not on its edges, where the
            // echo has not arrived yet or still rings. Up at once, down slowly: an echo
            // louder than thought raises the bar before it can open the gate.
            // (a block left below one step by the canceller counts as one: the least echo)
            // What the speaker leaves is what the block has beyond the room's noise.
            // Not while the canceller's estimate stands in for the coupling: a voice below the
            // threshold (at its quieter moments) would be taken for the echo, raised the
            // coupling at once to its own level and kept itself out (measured on the board: a
            // voice over the bot got in only at the bot's next pause).
            let room = self.room();
            let excess = libm::sqrtf((level * level - room * room).max(0.0));
            let ratio_db = 20.0 * libm::log10f(excess.max(1.0) / r);
            let dt = ms as f32 / 1000.0;
            self.coupling_db = if ratio_db > self.coupling_db {
                ratio_db
            } else {
                let fall = if self.fast { FALL_FAST_DB_S } else { FALL_DB_S };
                (self.coupling_db - fall * dt).max(ratio_db)
            };
        }
        if self.open_ms > 0 {
            if level <= threshold {
                self.open_ms = self.open_ms.saturating_sub(ms);
                if self.open_ms == 0 {
                    // (the hangover is over: what follows is weighed anew)
                    self.over_ms = 0;
                    self.voice = false;
                    self.event = Some(GateEvent::Shut);
                }
            }
            return Verdict::Pass;
        }
        if self.over_ms > 0 {
            Verdict::Hold
        } else {
            Verdict::Shut
        }
    }

    /// Open for a voice (not merely because nothing plays).
    pub fn voice(&self) -> bool {
        self.voice
    }

    /// The transition the last block made, if any (also on [`Echo`]: [`Echo::take_events`]).
    pub fn event(&self) -> Option<GateEvent> {
        self.event
    }
}

/// What the gate makes of a block ([`EchoGate::decide`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    /// Still weighing it: wait for a later block's verdict.
    Hold,
    Shut,
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    const RATE: u32 = 16_000;
    const BLOCK: usize = 128;

    fn noise(n: usize, amp: i32, seed: &mut u32) -> Vec<i16> {
        (0..n)
            .map(|_| {
                *seed ^= *seed << 13;
                *seed ^= *seed >> 17;
                *seed ^= *seed << 5;
                ((*seed % (2 * amp as u32 + 1)) as i32 - amp) as i16
            })
            .collect()
    }

    /// The microphone hears the reference `delay` samples late, `coupling_db` louder, plus
    /// `near` (the user). Returns which blocks passed.
    fn run(gate: &mut EchoGate, reference: &[i16], near: &[i16], coupling_db: f32) -> Vec<bool> {
        let delay = 80;
        let g = db_to_ratio(coupling_db);
        let mic: Vec<i16> = (0..reference.len())
            .map(|i| {
                let echo = if i >= delay {
                    reference[i - delay] as f32 * g
                } else {
                    0.0
                };
                (echo + near.get(i).copied().unwrap_or(0) as f32).clamp(-32768.0, 32767.0) as i16
            })
            .collect();
        mic.chunks(BLOCK)
            .zip(reference.chunks(BLOCK))
            .map(|(m, r)| gate.process(&mut m.to_vec(), r))
            .collect()
    }

    #[test]
    fn its_own_echo_never_opens_it_however_loud() {
        let mut seed = 7;
        // ten seconds of a loud bot, in bursts like speech, at every coupling up to the
        // assumed one: not one block of echo passes
        for coupling in [-20.0f32, -6.0, 0.0, 6.0, 12.0, 18.0, 25.0] {
            let mut gate = EchoGate::new(RATE);
            let mut reference = Vec::new();
            for k in 0..50 {
                let amp = [6000, 300, 9000, 0, 12000][k % 5];
                reference.extend(noise(3200, amp, &mut seed));
            }
            let passed = run(&mut gate, &reference, &[], coupling);
            // (before the first word: nothing to suppress)
            let first_echo = 80 / BLOCK + 1;
            let leaked = passed[first_echo..].iter().filter(|p| **p).count();
            assert_eq!(
                leaked, 0,
                "{leaked} blocks of echo passed at {coupling} dB coupling"
            );
        }
    }

    #[test]
    fn the_user_louder_than_the_echo_gets_through_and_silence_passes_at_once() {
        let mut seed = 9;
        let mut gate = EchoGate::new(RATE);
        // the bot speaks for 12 s at a coupling of -10 dB: the gate learns it
        let reference = noise(RATE as usize * 12, 6000, &mut seed);
        let passed = run(&mut gate, &reference, &[], -10.0);
        assert!(passed[2..].iter().all(|p| !p));
        assert!(
            (-11.0..-8.0).contains(&gate.coupling_db()),
            "learned {} dB",
            gate.coupling_db()
        );
        // the bot goes on; after half a second the user talks over it, about 20 dB above its
        // echo (echo RMS ≈ 3460 × 0.32; the user's ≈ 10 800)
        let reference = noise(RATE as usize * 2, 6000, &mut seed);
        let mut near = alloc::vec![0i16; RATE as usize / 2];
        near.extend(
            noise(RATE as usize, 1875, &mut seed)
                .iter()
                .map(|s| s.saturating_mul(10)),
        );
        let passed = run(&mut gate, &reference, &near, -10.0);
        let at = passed
            .iter()
            .position(|p| *p)
            .expect("the user never got through");
        let ms = at * BLOCK * 1000 / RATE as usize;
        assert!(
            (500..=700).contains(&ms),
            "the user got through after {ms} ms"
        );
        // the bot stops: within a second the gate is out of the way
        let reference = alloc::vec![0i16; RATE as usize];
        let quiet = noise(RATE as usize, 200, &mut seed);
        let passed = run(&mut gate, &reference, &quiet, -10.0);
        let open = passed.iter().position(|p| *p).unwrap();
        assert!(open * BLOCK * 1000 / (RATE as usize) < 1000);
        assert!(passed[open..].iter().all(|p| *p));
    }

    /// What the canceller adds to the gate: once it has adapted and the gate behind it has
    /// learnt its residue (a few seconds of the bot's speech after a start), a user quieter
    /// than the bot's echo gets through at their level (the gate alone needs 10 dB above the
    /// echo), and the echo itself stays out.
    #[test]
    fn with_the_canceller_a_voice_below_the_echo_gets_through() {
        let mut seed = 11;
        let mut echo = Echo::new(RATE);
        // the speaker's echo: the reference 1.25 ms late, at the same level (ERL 0 dB, as on
        // the board at its loudest call volume)
        let path = |reference: &[i16], i: usize| if i >= 20 { reference[i - 20] } else { 0 };
        let run = |echo: &mut Echo, reference: &[i16], near: &[i16]| -> Vec<i16> {
            let mut out = Vec::new();
            for (k, r) in reference.chunks(BLOCK).enumerate() {
                let m: Vec<i16> = (0..r.len())
                    .map(|j| {
                        let i = k * BLOCK + j;
                        path(reference, i).saturating_add(near.get(i).copied().unwrap_or(0))
                    })
                    .collect();
                echo.push(&m, r);
                let mut b = [0i16; BLOCK];
                while let Some((n, _)) = echo.pop(&mut b) {
                    out.extend_from_slice(&b[..n]);
                }
            }
            out
        };
        // six seconds of the bot alone: adapted, the echo out, the gate follows the canceller's
        // estimate of its residue
        let reference = noise(RATE as usize * 6, 6000, &mut seed);
        let out = run(&mut echo, &reference, &[]);
        let c = echo.canceller().unwrap();
        assert!(c.adapted, "{c:?}");
        let (e, left) = (
            rms(&reference[RATE as usize * 2..]),
            rms(&out[RATE as usize * 2..]),
        );
        assert!(
            20.0 * libm::log10f(f32::from(e) / f32::from(left.max(1))) > 25.0,
            "echo {e}, left {left}"
        );
        assert!(echo.gate().follows_canceller());
        // the user talks over the bot, 6 dB below its echo: a voiced sound (150 Hz and its
        // harmonics up to 3 kHz)
        let reference = noise(RATE as usize * 2, 6000, &mut seed);
        let near: Vec<i16> = (0..RATE as usize * 2)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                let v: f32 = (1..=20)
                    .map(|h| libm::sinf(core::f32::consts::TAU * 150.0 * h as f32 * t) / h as f32)
                    .sum();
                (v * 1950.0) as i16
            })
            .collect();
        let out = run(&mut echo, &reference, &near);
        let tail = RATE as usize;
        let (heard, said) = (rms(&out[tail..]), rms(&near[tail..]));
        let db = 20.0 * libm::log10f(f32::from(heard) / f32::from(said));
        assert!(db.abs() < 3.0, "the user at {db} dB ({heard} for {said})");
    }

    /// The board's situation: a microphone with its own noise (the room), an echo the
    /// canceller takes down to that noise. While only the bot speaks, nothing louder than the
    /// room leaves the gate (shut blocks carry noise at the room's level, not silence); a
    /// voice 6 dB below the echo and 15 dB above the room gets through.
    #[test]
    fn in_a_noisy_room_the_echo_stays_at_the_room_and_a_voice_above_it_passes() {
        let mut seed = 5;
        let mut echo = Echo::new(RATE);
        let room_amp = 520; // uniform: RMS 300
        let run = |echo: &mut Echo, reference: &[i16], near: &[i16], seed: &mut u32| {
            let room = noise(reference.len(), room_amp, seed);
            let mut out = Vec::new();
            for (k, r) in reference.chunks(BLOCK).enumerate() {
                let m: Vec<i16> = (0..r.len())
                    .map(|j| {
                        let i = k * BLOCK + j;
                        let e = if i >= 20 { reference[i - 20] } else { 0 };
                        e.saturating_add(room[i])
                            .saturating_add(near.get(i).copied().unwrap_or(0))
                    })
                    .collect();
                echo.push(&m, r);
                let mut b = [0i16; BLOCK];
                while let Some((n, _)) = echo.pop(&mut b) {
                    out.extend_from_slice(&b[..n]);
                }
            }
            out
        };
        // the room alone, then six seconds of the bot
        let quiet = alloc::vec![0i16; RATE as usize];
        run(&mut echo, &quiet, &[], &mut seed);
        let reference = noise(RATE as usize * 6, 6000, &mut seed);
        let out = run(&mut echo, &reference, &[], &mut seed);
        let worst = out[RATE as usize..].chunks(320).map(rms).max().unwrap();
        assert!(
            worst < 300 * 2,
            "the bot's echo left the gate: RMS {worst} in 20 ms"
        );
        // the user over the bot: a voiced sound (150 Hz and its harmonics), 6 dB below the
        // echo (RMS 3460), 15 dB above the room
        let reference = noise(RATE as usize * 2, 6000, &mut seed);
        let near: Vec<i16> = (0..RATE as usize * 2)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                let v: f32 = (1..=20)
                    .map(|h| libm::sinf(core::f32::consts::TAU * 150.0 * h as f32 * t) / h as f32)
                    .sum();
                (v * 1950.0) as i16
            })
            .collect();
        let out = run(&mut echo, &reference, &near, &mut seed);
        let heard = rms(&out[RATE as usize / 2..]);
        assert!(heard > 1200, "the user was not heard: RMS {heard}");
    }

    /// The first call after a start: nothing learnt yet (the pessimistic coupling), a reference
    /// that carries a few LSBs of noise while nothing plays, the microphone muted for its first
    /// 140 ms. The room is still learnt before the bot speaks, so what the gate shuts carries
    /// comfort noise at the room's level, not digital silence.
    #[test]
    fn the_room_is_learnt_before_the_first_answer_after_a_start() {
        let mut seed = 13;
        let mut gate = EchoGate::new(RATE);
        let mut mic = alloc::vec![0i16; RATE as usize * 140 / 1000];
        mic.extend(noise(RATE as usize - mic.len(), 520, &mut seed)); // RMS 300
        let dither = noise(RATE as usize, 5, &mut seed);
        run(&mut gate, &dither, &mic, -60.0);
        let room = gate.room();
        assert!((200.0..450.0).contains(&room), "room {room}");
        // the bot speaks: the shut blocks carry the room
        let reference = noise(BLOCK * 20, 6000, &mut seed);
        let mut out = noise(BLOCK * 20, 520, &mut seed);
        for (m, r) in out.chunks_mut(BLOCK).zip(reference.chunks(BLOCK)) {
            assert!(!gate.process(m, r));
        }
        let level = f32::from(rms(&out[BLOCK * 10..]));
        assert!(
            level > room * 0.6,
            "comfort noise at {level}, the room {room}"
        );
    }

    /// A voice that opened the gate while the bot spoke goes on at its level when the bot
    /// stops: no second fade from comfort noise (before 2026-12-13 the opening left the fade
    /// of the earlier shut blocks pending, and the quiet reference then faded the voice in
    /// again: 1000 RMS down to 11 in its first block). Opposite-sign inputs through the same
    /// gate state isolate what is left of the voice.
    #[test]
    fn a_voice_that_opened_the_gate_is_not_faded_when_the_bot_stops() {
        let mut gate = EchoGate::new(RATE);
        gate.process(&mut [40; BLOCK], &[0; BLOCK]);
        let voice = [1000i16; BLOCK];
        let mut masked = 0;
        for _ in 0..OPEN_AFTER_MS / 8 {
            let mut m = voice;
            gate.predict(60.0);
            if gate.process(&mut m, &[500; BLOCK]) {
                assert_eq!(m, voice);
            } else {
                masked += 8;
            }
        }
        // (without the look-ahead what is weighed is lost: `Echo` keeps it)
        assert_eq!(masked, OPEN_AFTER_MS - 8);
        for i in 0..150 {
            let (mut m, mut neg) = (voice, [-1000i16; BLOCK]);
            gate.predict(0.0);
            assert!(gate.clone().process(&mut neg, &[0; BLOCK]));
            assert!(gate.process(&mut m, &[0; BLOCK]));
            let left: Vec<i16> = m.iter().zip(neg).map(|(a, b)| (a - b) / 2).collect();
            assert_eq!(left, voice, "the voice dipped {} ms after the bot", i * 8);
        }
    }

    /// The look-ahead: what the gate weighed goes out as it was heard once the gate opens, in
    /// order, and as comfort noise when it was not a voice.
    #[test]
    fn what_the_gate_weighed_goes_out_whole_or_as_comfort_noise() {
        // (8 kHz: no canceller, the gate alone; blocks of 8 ms)
        const B: usize = 64;
        let mut echo = Echo::new(8000);
        let reference = [500i16; B];
        let mut b = [0i16; B];
        echo.push(&[40; B], &[0; B]);
        assert_eq!(echo.pop(&mut b), Some((B, true)));
        for k in 0..4 {
            echo.push(&[30; B], &reference);
            assert_eq!(echo.pop(&mut b), Some((B, false)), "{k}");
        }
        // (the threshold: the pessimistic coupling, +20 dB, plus the margin: 30 dB over the
        // reference) 64 ms over the threshold, a dip: weighed, then not a voice
        for _ in 0..8 {
            echo.push(&[20_000; B], &reference);
            assert_eq!(echo.pop(&mut b), None);
        }
        for _ in 0..DIP_MS / 8 {
            echo.push(&[30; B], &reference);
        }
        assert_eq!(echo.queued(), (0, 8 + DIP_MS as usize / 8));
        echo.push(&[30; B], &reference);
        let mut n = 0;
        while let Some((_, passed)) = echo.pop(&mut b) {
            assert!(!passed && b.iter().all(|s| s.abs() < 1000));
            n += 1;
        }
        assert_eq!(n, 9 + DIP_MS as usize / 8);
        // a voice: everything it said comes out
        for k in 0..OPEN_AFTER_MS as i16 / 8 {
            echo.push(&[20_000 + k; B], &reference);
        }
        for k in 0..OPEN_AFTER_MS as i16 / 8 {
            assert_eq!(echo.pop(&mut b), Some((B, true)));
            assert_eq!(b[0], 20_000 + k);
        }
        assert_eq!(echo.pop(&mut b), None);
        assert!(matches!(
            echo.take_events().collect::<Vec<_>>()[..],
            [
                GateEvent::Reject { over_ms: 64 },
                GateEvent::Open { held_ms: 88 }
            ]
        ));
    }

    #[test]
    fn without_a_reference_nothing_is_touched() {
        let mut gate = EchoGate::new(RATE);
        let mut seed = 3;
        let reference = alloc::vec![0i16; RATE as usize];
        let near = noise(RATE as usize, 8000, &mut seed);
        assert!(run(&mut gate, &reference, &near, 0.0).iter().all(|p| *p));
        assert_eq!(gate.shut_blocks(), 0);
    }
}
