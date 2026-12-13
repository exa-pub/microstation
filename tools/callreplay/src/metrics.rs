//! What a replay is measured by (see `docs/decisions/call-replay.md`).

use std::fmt::Write as _;

use grokvoice::turnlog::What;

use crate::replay::Outcome;

/// After a known start of the caller's speech, this long counts as the caller talking: a
/// barge-in or a gate opening in it is not false.
pub const TALK_MS: u64 = 3000;
/// A reference above this RMS (−40 dBFS) is the bot speaking.
const BOT_RMS: u16 = 330;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Metrics {
    pub audio_ms: u64,
    pub frames: u32,
    pub full_duplex: bool,
    /// Decided by the replay outside the caller's speech: the station's own barge-in
    /// confirmations (cuts), its suspicions (ducks), the echo gate opening for a "voice".
    pub false_cuts: u32,
    pub false_suspects: u32,
    pub false_gate_opens: u32,
    /// The same in the device's record of the capture.
    pub device_false: (u32, u32, u32),
    /// Server barge-ins as recorded (`speech_started` while the bot spoke; the replay plays
    /// them back, it does not decide them).
    pub server_cuts: u32,
    /// Per known start of the caller's speech: its time (ms), how much of its start the echo
    /// gate kept back (ms; full duplex), how long until the bot was cut (ms).
    pub onsets: Vec<(u64, Option<u32>, Option<u32>)>,
    /// The canceller's own figures at the end: ERLE, leak (dB), adapted.
    pub canceller: Option<(f32, f32, bool)>,
    /// While only the bot speaks: what the echo control takes away (microphone over its
    /// output, dB) and what is sent then (dBFS, after the level control).
    pub suppression_db: Option<f32>,
    pub residual_dbfs: Option<f32>,
    /// Host microseconds per 20 ms frame: all, the most, and by stage (echo, level, front,
    /// session).
    pub cpu_us: f32,
    pub cpu_max_us: f32,
    pub cpu_stages_us: [f32; 4],
    /// FNV-1a of the wire frames and the decisions: equal outputs, equal digests.
    pub digest: u64,
    pub wire_frames: usize,
    pub decisions: usize,
}

fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(0x0100_0000_01b3);
    }
}

fn db(x: f64) -> f32 {
    (10.0 * x.max(1e-12).log10()) as f32
}

pub fn measure(o: &Outcome, rate: u32, full_duplex: bool) -> Metrics {
    let talking = |t_us: u64| {
        o.onsets
            .iter()
            .any(|&(_, at)| t_us >= at && t_us < at + TALK_MS * 1000)
    };
    let count = |what: What| {
        o.turns
            .iter()
            .filter(|&&(t, w, _, _)| w == what && !talking(t))
            .count() as u32
    };
    let device = |what: What| {
        o.device_turns
            .iter()
            .filter(|&&(t, w, _, _)| w == what as u16 && !talking(t))
            .count() as u32
    };
    let server_cuts = o
        .turns
        .iter()
        .filter(|&&(t, w, a, _)| w == What::Interrupted && a == 1 && !talking(t))
        .count() as u32;
    // (the canceller's output is one block late: what the caller said in block b comes out in
    // block b + 1)
    let onsets = o
        .onsets
        .iter()
        .map(|&(pos, at)| {
            let clipped = full_duplex.then(|| {
                let b = (pos / 128 + 1) as usize;
                o.blocks
                    .iter()
                    .skip(b)
                    .position(|blk| blk.passed)
                    .map_or(u32::MAX, |k| {
                        (k as u64 * 128 * 1000 / u64::from(rate)) as u32
                    })
            });
            let cut = o
                .turns
                .iter()
                .find(|&&(t, w, _, _)| t >= at && w == What::Interrupted)
                .map(|&(t, ..)| ((t - at) / 1000) as u32);
            (at / 1000, clipped, cut)
        })
        .collect();
    // only the bot: blocks whose reference sounds, outside the caller's speech
    let (mut mic, mut out) = (0f64, 0f64);
    let bot: Vec<bool> = o.blocks.iter().map(|b| b.ref_rms > BOT_RMS).collect();
    let talk_blocks: Vec<bool> = (0..o.blocks.len())
        .map(|j| {
            let pos = j as u64 * 128;
            o.onsets
                .iter()
                .any(|&(p, _)| pos + 256 >= p && pos < p + TALK_MS * u64::from(rate) / 1000)
        })
        .collect();
    for (j, b) in o.blocks.iter().enumerate() {
        // (and the block after it: the canceller's output is one block late)
        if bot[j] && j + 1 < o.blocks.len() && bot[j + 1] && !talk_blocks[j] {
            mic += f64::from(b.mic_rms).powi(2);
            out += f64::from(o.blocks[j + 1].out_rms).powi(2);
        }
    }
    let suppression_db = (full_duplex && mic > 0.0).then(|| db(mic / out.max(1.0)));
    let (mut sent, mut n) = (0f64, 0u32);
    for f in &o.frames {
        let (a, z) = ((f.pos / 128) as usize, ((f.pos + 319) / 128 + 1) as usize);
        if z < bot.len() && (a.saturating_sub(1)..z).all(|j| bot[j] && !talk_blocks[j]) {
            sent += f64::from(f.rms).powi(2);
            n += 1;
        }
    }
    let residual_dbfs =
        (full_duplex && n > 0).then(|| db(sent / f64::from(n) / (32768.0f64 * 32768.0)));
    let cpu = &o.cpu;
    let per = |ns: u64| ns as f32 / 1000.0 / cpu.frames.max(1) as f32;
    let mut digest = 0xcbf2_9ce4_8422_2325u64;
    for w in &o.wire {
        fnv(&mut digest, w.as_bytes());
        fnv(&mut digest, b"\n");
    }
    for d in &o.decisions {
        fnv(&mut digest, d.as_bytes());
        fnv(&mut digest, b"\n");
    }
    Metrics {
        audio_ms: o.mic_samples * 1000 / u64::from(rate.max(1)),
        frames: cpu.frames,
        full_duplex,
        false_cuts: count(What::LocalConfirmed),
        false_suspects: count(What::Suspect),
        false_gate_opens: count(What::GateOpen),
        device_false: (
            device(What::LocalConfirmed),
            device(What::Suspect),
            device(What::GateOpen),
        ),
        server_cuts,
        onsets,
        canceller: o.canceller,
        suppression_db,
        residual_dbfs,
        cpu_us: per(cpu.echo_ns + cpu.level_ns + cpu.front_ns + cpu.session_ns),
        cpu_max_us: cpu.max_frame_ns as f32 / 1000.0,
        cpu_stages_us: [
            per(cpu.echo_ns),
            per(cpu.level_ns),
            per(cpu.front_ns),
            per(cpu.session_ns),
        ],
        digest,
        wire_frames: o.wire.len(),
        decisions: o.decisions.len(),
    }
}

impl Metrics {
    /// The report, a few lines.
    pub fn report(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(
            s,
            "audio {:.1} s, {} frames, {} duplex, {} known start(s) of the caller's speech",
            self.audio_ms as f32 / 1000.0,
            self.frames,
            if self.full_duplex { "full" } else { "half" },
            self.onsets.len()
        );
        let (dc, ds, dg) = self.device_false;
        let _ = writeln!(
            s,
            "false barge-ins (outside the caller's speech): station cuts {}, suspicions {}, gate opens {} (device: {dc}, {ds}, {dg}); server cuts as recorded {}",
            self.false_cuts, self.false_suspects, self.false_gate_opens, self.server_cuts
        );
        for (at, clipped, cut) in &self.onsets {
            let _ = writeln!(
                s,
                "caller from {}.{:03} s: start clipped {}, bot cut {}",
                at / 1000,
                at % 1000,
                match clipped {
                    None => "n/a (no echo gate)".to_string(),
                    Some(u32::MAX) => "all of it".to_string(),
                    Some(ms) => format!("{ms} ms"),
                },
                cut.map_or("never".to_string(), |ms| format!("after {ms} ms"))
            );
        }
        if let Some((erle, leak, adapted)) = self.canceller {
            let _ = writeln!(
                s,
                "echo: canceller ERLE {erle:.1} dB, leak {leak:.1} dB, {}adapted; while only the bot speaks the echo control takes {} away and {} is sent",
                if adapted { "" } else { "not " },
                self.suppression_db.map_or("?".into(), |d| format!("{d:.1} dB")),
                self.residual_dbfs.map_or("?".into(), |d| format!("{d:.1} dBFS"))
            );
        }
        let [e, l, f, x] = self.cpu_stages_us;
        let _ = writeln!(
            s,
            "cpu (this host): {:.1} us per 20 ms frame (echo {e:.1}, level {l:.1}, front {f:.1}, session {x:.1}), most {:.0} us",
            self.cpu_us, self.cpu_max_us
        );
        let _ = writeln!(
            s,
            "digest {:016x} ({} wire frames, {} decisions)",
            self.digest, self.wire_frames, self.decisions
        );
        s
    }
}
