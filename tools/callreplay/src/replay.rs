//! A capture through the station's uplink chain, frame by frame, as the device runs it:
//!
//! * full duplex (the Waveshare board): microphone and reference in blocks of 8 ms through the
//!   echo control (canceller, gate, look-ahead: the audio task's `record`), the blocks read
//!   into frames of 20 ms behind the level control (`MicLease::read`), the call's high-pass,
//!   level meter and voice detector, then the session (`caller_heard`, `push_mic`: barge-in
//!   and turns, the wire frames);
//! * half duplex (the Core2): the blocks into the audio task's frame path (level control,
//!   high-pass, encoder, voice detector: `WirePath`), its frames to the session
//!   (`push_mic_wire`).
//!
//! The session is the real one over an in-memory line; the server's events are made again
//! from the capture at the times they came, and the speaker's state follows the device's
//! records. Time is the capture's: every run of the same capture gives the same bytes.
//!
//! The replay is open-loop: the server and the speaker do what they did on the device. After
//! a decision of the replay that differs from the device's, the rest is the device's world.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Instant as HostInstant;

use audiokit::level::{rms, LevelMeter};
use audiokit::turn::{Duplex, TurnConfig};
use callaudio::echo::{Echo, GateEvent};
use callaudio::uplink::Uplink;
use callaudio::wire::{MicWire, WirePath, LEVEL, NEW, REOPENED};
use callaudio::MicFront;
use grokvoice::call::{
    CallBuffers, CallConfig, CallEvent, CallSession, EndUserCredential, VoiceSecret,
};
use grokvoice::turnlog::{self, What};

use crate::capture::{kind, Capture, Rec};
use crate::clock;
use crate::server::{Events, Line, MemStream, NoClock, OneShot, ReplaySink, Speaker, Xorshift};

/// The session's turn record and the clock are global: one replay at a time.
static ONE: Mutex<()> = Mutex::new(());

/// The audio task's block (`PcmBlock::CAP`).
const BLOCK: usize = 128;

/// A 20 ms frame as it went to the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    /// When (capture time, µs), and where in the uplink (samples since the first).
    pub t_us: u64,
    pub pos: u64,
    /// RMS after the level control and the high-pass (what is sent).
    pub rms: u16,
    /// The call's voice detector after this frame.
    pub speech: bool,
}

/// A block of 8 ms through the echo control (full duplex): what went in and what came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Block {
    pub mic_rms: u16,
    pub ref_rms: u16,
    /// Out of the echo control, before the level control.
    pub out_rms: u16,
    /// It passed the gate (else comfort noise went on in its place).
    pub passed: bool,
}

/// Host time per frame, nanoseconds, by stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cpu {
    pub frames: u32,
    pub echo_ns: u64,
    pub level_ns: u64,
    pub front_ns: u64,
    pub session_ns: u64,
    /// The most one frame took (all stages).
    pub max_frame_ns: u64,
}

#[derive(Debug, Default)]
pub struct Outcome {
    /// The session's text frames to the server.
    pub wire: Vec<String>,
    /// What the chain decided, one line each: `t_ms what`.
    pub decisions: Vec<String>,
    /// The turn record's entries of the replay and of the device: (µs, what, a, b).
    pub turns: Vec<(u64, What, u16, u16)>,
    pub device_turns: Vec<(u64, u16, u32, u32)>,
    pub frames: Vec<Frame>,
    /// Per 128 samples of the microphone, in order (full duplex).
    pub blocks: Vec<Block>,
    /// Known starts of the caller's speech: microphone sample positions and their time (µs).
    pub onsets: Vec<(u64, u64)>,
    /// The canceller at the end: ERLE and leak (dB), adapted.
    pub canceller: Option<(f32, f32, bool)>,
    pub cpu: Cpu,
    pub mic_samples: u64,
}

/// What the call does with the microphone besides the session (convo's call loop).
struct Front {
    front: MicFront,
    meter: LevelMeter,
}

impl Front {
    fn new(rate: u32) -> Self {
        Self {
            front: MicFront::new(rate),
            meter: LevelMeter::new(rate, 200),
        }
    }
}

struct Run<'b> {
    call: CallSession<'b, MemStream, Xorshift, ReplaySink>,
    line: Rc<RefCell<Line>>,
    speaker: Rc<RefCell<Speaker>>,
    events: Events,
    out: Outcome,
    rate: u32,
    half: bool,
    muted: bool,
    ended: bool,
    turns_seen: usize,
    // full duplex: the audio task's echo control and block, the lease's level control and
    // the call's frame
    echo: Option<Box<Echo>>,
    level: Option<Uplink>,
    mic: Vec<i16>,
    reference: Vec<i16>,
    frame: Vec<i16>,
    fill: usize,
    front: Front,
    /// The first block of `out.blocks` the echo control has not handed on yet.
    out_next: usize,
    // half duplex: the audio task's frame path and the way to the call
    wire: MicWire,
    path: WirePath,
    opened: u32,
    chars: Vec<u8>,
    // the frame being timed
    frame_ns: u64,
}

pub fn run(cap: &Capture) -> Outcome {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    clock::reset();
    let h = cap.header;
    let duplex = match h.duplex {
        0 => Duplex::Half,
        1 => Duplex::FullNoAec,
        _ => Duplex::Full,
    };
    let line = Rc::new(RefCell::new(Line::default()));
    let speaker = Rc::new(RefCell::new(Speaker {
        idle: true,
        ..Speaker::default()
    }));
    let mut connector = OneShot(Some(MemStream(line.clone())));
    let secret = VoiceSecret {
        websocket_url: "ws://replay.invalid/v1/realtime",
        model: "replay",
        client_secret: "replay",
        credential: EndUserCredential::CursorGrant("replay"),
        expires_at_unix_seconds: 0,
        server_run: false,
    };
    let mut cfg = CallConfig::new(duplex, h.mic_rate, h.speaker_rate);
    cfg.mic_chunk_ms = h.frame_ms;
    if let Some(db) = h.coupling_db {
        let mut turn = TurnConfig::new(duplex, h.mic_rate);
        turn.initial_coupling_db = db;
        cfg.turn = Some(turn);
    }
    // (the station's buffers: `station::voice::VoiceMem`)
    let (mut rx, mut tx, mut hold) = (
        vec![0u8; 2048],
        vec![0u8; 48 * 1024],
        vec![0u8; grokvoice::call::CALL_HOLD],
    );
    let call = clock::ready(CallSession::dial(
        &mut connector,
        &secret,
        &cfg,
        CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        },
        Xorshift(0x5eed),
        ReplaySink(speaker.clone()),
        &NoClock,
    ))
    .expect("the replay's session dials");
    let half = duplex == Duplex::Half;
    let mut run = Run {
        call,
        line,
        speaker,
        events: Events::default(),
        out: Outcome::default(),
        rate: h.mic_rate,
        half,
        muted: false,
        ended: false,
        turns_seen: 0,
        echo: (!half).then(|| Box::new(Echo::new(h.mic_rate))),
        level: h.uplink_level.then(|| Uplink::new(h.mic_rate)),
        mic: Vec::with_capacity(BLOCK),
        reference: Vec::with_capacity(BLOCK),
        frame: vec![0; (h.mic_rate / 50) as usize],
        fill: 0,
        front: Front::new(h.mic_rate),
        out_next: 0,
        wire: MicWire::new(),
        path: WirePath::default(),
        opened: 0,
        chars: vec![0u8; callaudio::wire::CHARS],
        frame_ns: 0,
    };
    run.turns();
    for rec in &cap.recs {
        clock::set(u64::from(rec.t_us()));
        match rec {
            Rec::Audio { frames, .. } => {
                // (the board's engine takes the microphone and the reference out of its frames)
                let n = frames.len() / usize::from(h.echo_ref.slots().slots());
                let (mut mic, mut reference) = (vec![0i16; n], vec![0i16; n]);
                h.echo_ref.split(frames, &mut mic, &mut reference);
                run.audio(&mic, &reference)
            }
            Rec::Ev {
                kind, x, a, b, c, ..
            } => run.event(*kind, *x, *a, *b, *c),
        }
        if run.ended {
            break;
        }
    }
    if let Some(echo) = &run.echo {
        run.out.canceller = echo.canceller().map(|c| (c.erle_db, c.leak_db, c.adapted));
    }
    run.out.wire = core::mem::take(&mut run.line.borrow_mut().sent);
    run.out
}

impl Run<'_> {
    fn decide(&mut self, what: String) {
        let t = clock::now_us();
        self.out
            .decisions
            .push(format!("{:>6}.{:03} {what}", t / 1000, t % 1000));
    }

    /// New entries of the session's turn record become decisions.
    fn turns(&mut self) {
        let log = turnlog::snapshot();
        if log.count() < self.turns_seen {
            // (the record began anew: the dial)
            self.turns_seen = 0;
        }
        let new = log.count() - self.turns_seen;
        let entries: Vec<_> = log.entries().copied().collect();
        let skip = entries.len().saturating_sub(new.min(entries.len()));
        for e in &entries[skip..] {
            self.out.turns.push((clock::now_us(), e.what, e.a, e.b));
            self.decide(format!("turn {e}"));
        }
        self.turns_seen = log.count();
        let acts = std::mem::take(&mut self.speaker.borrow_mut().acts);
        for a in acts {
            self.decide(format!("speaker {a}"));
        }
    }

    /// The session's events until it waits for input (as the call's loop asks for them).
    fn pump(&mut self) {
        let mut idle = 0;
        while idle < 3 && !self.ended {
            let seen = {
                let mut next = std::pin::pin!(self.call.next_event());
                match clock::poll_once(next.as_mut()) {
                    std::task::Poll::Ready(ev) => Some(match ev {
                        CallEvent::Ready => Some("ready".to_string()),
                        CallEvent::TurnState(s) => Some(format!("turn state {s:?}")),
                        CallEvent::Interrupted(r) => Some(format!("interrupted {r:?}")),
                        CallEvent::Ended { reason, .. } => {
                            self.ended = true;
                            Some(format!("ended {reason:?}"))
                        }
                        _ => None,
                    }),
                    std::task::Poll::Pending => None,
                }
            };
            match seen {
                Some(Some(what)) => {
                    idle = 0;
                    self.turns();
                    self.decide(what);
                }
                Some(None) => idle = 0,
                None => idle += 1,
            }
        }
        self.turns();
    }

    fn event(&mut self, k: u8, x: u16, a: u32, b: u32, c: u32) {
        match k {
            kind::EVENT => {
                if let Some(json) = self.events.make(a, b, c) {
                    crate::server::ws_text(&mut self.line.borrow_mut().input, &json);
                    self.pump();
                }
            }
            kind::PLAY_POP => self.speaker.borrow_mut().popped(a, b, c & 0xffff, x),
            kind::MUTE => {
                self.muted = a != 0;
                let _ = clock::ready(self.call.mute(self.muted));
                self.turns();
            }
            kind::TURN => self.out.device_turns.push((clock::now_us(), x, a, b)),
            kind::MIC_OPEN => self.mic_open(),
            kind::ONSET => self
                .out
                .onsets
                .push((self.out.mic_samples, clock::now_us())),
            _ => {}
        }
    }

    /// A microphone stream starts: the audio task's block, the call's frame and high-pass
    /// begin anew (the echo control forgets what it held; on a half-duplex board the frame
    /// path is told).
    fn mic_open(&mut self) {
        self.mic.clear();
        self.reference.clear();
        if let Some(echo) = &mut self.echo {
            echo.purge();
            // (what it held is gone)
            self.out_next = self.out.blocks.len();
        }
        self.fill = 0;
        self.front.front.reopened();
        if self.half {
            let mut flags = REOPENED;
            if self.opened == 0 {
                flags |= NEW;
            }
            if self.level.is_some() {
                flags |= LEVEL;
            }
            self.wire.start(flags);
        }
        self.opened += 1;
    }

    fn audio(&mut self, mic: &[i16], reference: &[i16]) {
        self.out.mic_samples += mic.len() as u64;
        // (the audio task sends a block when it is full)
        let mut at = 0;
        while at < mic.len() {
            let n = (BLOCK - self.mic.len()).min(mic.len() - at);
            self.mic.extend_from_slice(&mic[at..at + n]);
            self.reference.extend_from_slice(&reference[at..at + n]);
            at += n;
            if self.mic.len() == BLOCK {
                let (m, r) = (
                    core::mem::take(&mut self.mic),
                    core::mem::take(&mut self.reference),
                );
                if self.half {
                    self.half_block(&m);
                } else {
                    self.full_block(&m, &r);
                }
                self.mic = m;
                self.mic.clear();
                self.reference = r;
                self.reference.clear();
            }
        }
    }

    // ----------------------------------------------------------------------- full duplex

    fn full_block(&mut self, mic: &[i16], reference: &[i16]) {
        let t = HostInstant::now();
        let echo = self.echo.as_mut().expect("full duplex");
        echo.push(mic, reference);
        let mut gate = Vec::new();
        for e in echo.take_events() {
            // (as the audio task notes them)
            match e {
                GateEvent::Open { held_ms } => turnlog::note(What::GateOpen, held_ms, 0),
                GateEvent::Reject { over_ms } => turnlog::note(What::GateReject, over_ms, 0),
                GateEvent::Shut => turnlog::note(What::GateShut, 0, 0),
            }
            gate.push(e);
        }
        let mut popped = Vec::new();
        let mut out = [0i16; BLOCK];
        while let Some((n, passed)) = echo.pop(&mut out) {
            popped.push((out[..n].to_vec(), passed));
        }
        self.frame_ns += t.elapsed().as_nanos() as u64;
        self.out.cpu.echo_ns += t.elapsed().as_nanos() as u64;
        self.out.blocks.push(Block {
            mic_rms: rms(mic),
            ref_rms: rms(reference),
            ..Block::default()
        });
        // (what comes out are the oldest blocks without an outcome, in order)
        for (block, passed) in popped {
            if let Some(b) = self.out.blocks.get_mut(self.out_next) {
                b.out_rms = rms(&block);
                b.passed = passed;
            }
            self.out_next += 1;
            self.lease(&block);
        }
        if !gate.is_empty() {
            self.turns();
        }
    }

    /// The conversation reads the block (`MicLease::read`: the level control on what it
    /// reads, into the call's frame of 20 ms).
    fn lease(&mut self, block: &[i16]) {
        let mut pos = 0;
        let len = self.frame.len();
        while pos < block.len() {
            let n = (len - self.fill).min(block.len() - pos);
            let piece = &mut self.frame[self.fill..self.fill + n];
            piece.copy_from_slice(&block[pos..pos + n]);
            let t = HostInstant::now();
            if let Some(level) = &mut self.level {
                for c in piece.chunks_mut(len) {
                    level.process(c);
                }
            }
            let ns = t.elapsed().as_nanos() as u64;
            self.out.cpu.level_ns += ns;
            self.frame_ns += ns;
            self.fill += n;
            pos += n;
            if self.fill == len {
                self.fill = 0;
                self.full_frame();
            }
        }
    }

    /// One frame of the call (convo's call loop, the samples' way).
    fn full_frame(&mut self) {
        let t = HostInstant::now();
        let muted = self.muted;
        let frame = &mut self.frame;
        let f = &mut self.front;
        f.front.filter(frame);
        f.meter.update(frame);
        f.front.hear(frame);
        let (speech, active, level) = (f.front.speech(), f.front.active(), rms(frame));
        let ns = t.elapsed().as_nanos() as u64;
        self.out.cpu.front_ns += ns;
        self.frame_ns += ns;
        let t = HostInstant::now();
        self.call
            .caller_heard(speech && !muted, active && !muted, level);
        let _ = clock::ready(self.call.push_mic(&self.frame));
        self.pump();
        self.end_frame(t, level, speech);
    }

    fn end_frame(&mut self, t: HostInstant, level: u16, speech: bool) {
        let ns = t.elapsed().as_nanos() as u64;
        self.out.cpu.session_ns += ns;
        self.frame_ns += ns;
        let cpu = &mut self.out.cpu;
        cpu.frames += 1;
        cpu.max_frame_ns = cpu.max_frame_ns.max(core::mem::take(&mut self.frame_ns));
        let pos = self.out.frames.len() as u64 * u64::from(self.rate / 50);
        self.out.frames.push(Frame {
            t_us: clock::now_us(),
            pos,
            rms: level,
            speech,
        });
    }

    // ----------------------------------------------------------------------- half duplex

    fn half_block(&mut self, block: &[i16]) {
        let t = HostInstant::now();
        let mode = self.wire.mode();
        if mode & callaudio::wire::ON == 0 {
            return;
        }
        self.path.feed(&self.wire, mode, self.rate, block);
        self.frame_ns += t.elapsed().as_nanos() as u64;
        self.out.cpu.front_ns += t.elapsed().as_nanos() as u64;
        loop {
            let got = {
                let mut pop = std::pin::pin!(self.wire.pop(&mut self.chars));
                clock::poll_once(pop.as_mut())
            };
            let std::task::Poll::Ready(f) = got else {
                break;
            };
            let t = HostInstant::now();
            let muted = self.muted;
            self.front
                .meter
                .update_measured(f.samples as usize, f.peak, f.rms);
            self.call
                .caller_heard(f.speech && !muted, f.active && !muted, f.rms);
            let chars = &self.chars[..usize::from(f.chars).min(self.chars.len())];
            let _ = clock::ready(self.call.push_mic_wire(chars, f.wire_samples as usize));
            self.pump();
            self.end_frame(t, f.rms, f.speech);
        }
    }
}
