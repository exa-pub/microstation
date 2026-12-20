//! Synthetic captures: a voiced bot through a made-up echo path into a quiet room, the server's
//! events and the playout as a call would have them, and a caller at known times. No voice of
//! anybody: the bench's tests run on these, and they are what the format looks like.

use callaudio::echoref::{EchoRef, Slots};

use crate::capture::{kind, Capture, Header, Rec};

const RATE: usize = 16_000;
/// The Waveshare board's engine hands out 4 ms at a time.
const READ: usize = 64;
/// The speaker's rate (the playout's samples).
const SPK: u32 = 24_000;

/// A sound that plays from `from` for `ms`, at `rms`, with its pitch.
struct Voice {
    from: f32,
    ms: u32,
    f0: f32,
    rms: f32,
    /// Syllables: on, off (ms).
    syl: (u32, u32),
}

impl Voice {
    fn sample(&self, i: usize) -> f32 {
        let t = i as f32 / RATE as f32 - self.from;
        if t < 0.0 || t * 1000.0 >= self.ms as f32 {
            return 0.0;
        }
        let ms = (t * 1000.0) as u32 % (self.syl.0 + self.syl.1);
        if ms >= self.syl.0 {
            return 0.0;
        }
        // (a soft edge: 10 ms in and out)
        let edge = (ms.min(self.syl.0 - ms) as f32 / 10.0).min(1.0);
        let v: f32 = (1..=12)
            .map(|h| libm::sinf(std::f32::consts::TAU * self.f0 * h as f32 * t) / h as f32)
            .sum();
        // (the sum of 1/h harmonics has an RMS of about 0.9)
        v / 0.9 * self.rms * edge
    }
}

struct Plan {
    header: Header,
    secs: f32,
    /// What the bot says: when its audio is played (s) and for how long (ms); when its
    /// response begins on the line (s).
    answers: Vec<(f32, u32, f32)>,
    /// The playout of an answer stops here (a cut), if it does.
    cut_at: Option<f32>,
    caller: Vec<Voice>,
    /// The microphone is open (half duplex: in the caller's turns only).
    open: Vec<(f32, f32)>,
    /// Server events besides the answers': (s, kind, audio ms + 1).
    server: Vec<(f32, u32, u32)>,
}

fn noise(seed: &mut u32) -> f32 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 17;
    *seed ^= *seed << 5;
    (*seed as f32 / u32::MAX as f32) * 2.0 - 1.0
}

fn us(s: f32) -> u32 {
    (s * 1e6) as u32
}

fn build(plan: Plan) -> Capture {
    let n = (plan.secs * RATE as f32) as usize;
    // the speaker's sound: the bot's answers as played (cut short by a barge-in)
    let bot: Vec<Voice> = plan
        .answers
        .iter()
        .map(|&(at, ms, _)| {
            let end = plan
                .cut_at
                .filter(|&c| c > at && c < at + ms as f32 / 1000.0);
            Voice {
                from: at,
                ms: end.map_or(ms, |c| ((c - at) * 1000.0) as u32),
                f0: 140.0,
                rms: 3000.0,
                syl: (180, 70),
            }
        })
        .collect();
    let reference: Vec<i16> = (0..n)
        .map(|i| bot.iter().map(|v| v.sample(i)).sum::<f32>() as i16)
        .collect();
    // the echo path: 1.2 ms late at -6 dB, two reflections; a quiet room (-63 dBFS)
    let mut seed = 0x2545_f491u32;
    let mic: Vec<i16> = (0..n)
        .map(|i| {
            let at = |d: usize| i.checked_sub(d).map_or(0.0, |j| f32::from(reference[j]));
            let echo = 0.5 * at(19) + 0.2 * at(45) + 0.08 * at(90);
            let near: f32 = plan.caller.iter().map(|v| v.sample(i)).sum();
            (echo + near + noise(&mut seed) * 40.0).clamp(-32768.0, 32767.0) as i16
        })
        .collect();
    // a board-loopback frame's other slots: a second microphone, further from the speaker
    let layout = plan.header.echo_ref.slots();
    let other: Vec<i16> = match plan.header.echo_ref {
        EchoRef::CodecInternal => Vec::new(),
        EchoRef::BoardLoopback(_) => {
            let mut seed = 0x9e37_79b9u32;
            (0..n)
                .map(|i| {
                    let at = |d: usize| i.checked_sub(d).map_or(0.0, |j| f32::from(reference[j]));
                    let echo = 0.3 * at(31) + 0.15 * at(60);
                    let near: f32 = plan.caller.iter().map(|v| v.sample(i)).sum::<f32>() * 0.8;
                    (echo + near + noise(&mut seed) * 40.0).clamp(-32768.0, 32767.0) as i16
                })
                .collect()
        }
    };
    let (mic, reference_, other) = (&mic, &reference, &other);
    let frame = |i: usize| {
        (0..layout.slots()).map(move |k| match k {
            k if k == layout.mic() => mic[i],
            k if k == layout.reference() => reference_[i],
            _ => other[i],
        })
    };
    let mut recs: Vec<(u32, u8, Rec)> = Vec::new();
    let mut ev = |t: f32, order: u8, kind: u8, x: u16, a: u32, b: u32, c: u32| {
        recs.push((
            us(t),
            order,
            Rec::Ev {
                t_us: us(t),
                kind,
                x,
                a,
                b,
                c,
            },
        ))
    };
    ev(0.0, 0, kind::EVENT, 0, 0, 0, 0);
    for &(at, ms, began) in &plan.answers {
        let end_play = plan
            .cut_at
            .filter(|&c| c > at && c < at + ms as f32 / 1000.0)
            .unwrap_or(at + ms as f32 / 1000.0);
        ev(began, 0, kind::EVENT, 0, 3, 0, 0);
        ev(began + 0.05, 0, kind::EVENT, 0, 7, 0, 0);
        // the audio arrives at twice the speed it is played, 100 ms per delta
        let pieces = ms / 100;
        for k in 0..pieces {
            let t = began + 0.1 + k as f32 * 0.05;
            if plan.cut_at.is_some_and(|c| t >= c) {
                break;
            }
            ev(t, 0, kind::EVENT, 0, 5, SPK / 10, 0);
        }
        let done = began + 0.1 + pieces as f32 * 0.05;
        if plan.cut_at.is_none_or(|c| done < c) {
            ev(done, 0, kind::EVENT, 0, 6, 0, 0);
            ev(done, 0, kind::EVENT, 0, 8, 0, 0);
            ev(done + 0.05, 0, kind::EVENT, 0, 4, 0, 0);
        }
        // the playout: 20 ms per pop while it plays, then once more with nothing (idle)
        let total = (ms as u64 * u64::from(SPK) / 1000) as u32;
        let mut t = at;
        let mut played = 0u32;
        while t < end_play {
            played += 480;
            let i = (t * RATE as f32) as usize;
            let level = reference
                .get(i..(i + 320).min(n))
                .map_or(0, audiokit::level::rms);
            // (queued: what has arrived and is not played yet)
            let arrived = ((((t - began - 0.1) / 0.05).floor() + 1.0).max(0.0) as u32).min(pieces)
                * (SPK / 10);
            ev(
                t,
                1,
                kind::PLAY_POP,
                level,
                480,
                arrived.min(total).saturating_sub(played),
                480,
            );
            t += 0.02;
        }
        ev(t, 1, kind::PLAY_POP, 0, 480, 0, 0);
    }
    for &(t, kind_, ms1) in &plan.server {
        ev(t, 0, kind::EVENT, 0, kind_, 0, ms1);
    }
    for v in &plan.caller {
        ev(v.from, 2, kind::ONSET, 0, 0, 0, 0);
    }
    for &(from, _) in &plan.open {
        ev(from, 2, kind::MIC_OPEN, 0, RATE as u32, 0, 0);
    }
    for &(from, to) in &plan.open {
        let (a, z) = (
            (from * RATE as f32) as usize,
            ((to * RATE as f32) as usize).min(n),
        );
        for start in (a..z).step_by(READ) {
            let end = (start + READ).min(z);
            let t = start as f32 / RATE as f32;
            recs.push((
                us(t),
                3,
                Rec::Audio {
                    t_us: us(t),
                    frames: (start..end).flat_map(frame).collect(),
                },
            ));
        }
    }
    // (in time; at the same moment events, the playout, marks, then the audio)
    recs.sort_by_key(|r| (r.0, r.1));
    Capture {
        header: plan.header,
        recs: recs.into_iter().map(|r| r.2).collect(),
    }
}

/// Full duplex, only the bot speaks (two answers): nothing should cut it.
pub fn bot_only() -> Capture {
    build(Plan {
        header: Header::FULL,
        secs: 13.0,
        answers: vec![(1.2, 5000, 1.0), (8.2, 3000, 8.0)],
        cut_at: None,
        caller: vec![],
        open: vec![(0.1, 13.0)],
        server: vec![],
    })
}

/// Full duplex, the caller talks over the bot's first answer at 7 s (six seconds into it: the
/// echo control has learnt the room); the server hears it and the device's playout stops; the
/// bot answers again.
pub fn barge() -> Capture {
    build(barge_plan())
}

fn barge_plan() -> Plan {
    Plan {
        header: Header::FULL,
        secs: 14.0,
        answers: vec![(1.2, 10_000, 1.0), (9.8, 2000, 9.6)],
        cut_at: Some(7.4),
        caller: vec![Voice {
            from: 7.0,
            ms: 2000,
            f0: 210.0,
            rms: 3500.0,
            syl: (260, 40),
        }],
        open: vec![(0.1, 14.0)],
        server: vec![
            // (`audio_start_ms`: the caller's input time, the microphone's since it opened)
            (7.35, 9, 6900 + 1),
            (7.4, 4, 0),
            (9.3, 10, 9200 + 1),
            (9.5, 11, 0),
        ],
    }
}

/// [`barge`] as a board-loopback board captures it: four TDM slots, the microphone in the first,
/// the reference in the second, a second microphone in the others (an ES7210 with the speaker
/// wired into MIC3). Its replay is [`barge`]'s, byte for byte.
pub fn loopback() -> Capture {
    let mut plan = barge_plan();
    plan.header.echo_ref = EchoRef::BoardLoopback(Slots::new(4, 0, 1).unwrap());
    build(plan)
}

/// Half duplex: the caller speaks, the microphone closes while the bot answers, and opens again.
pub fn half() -> Capture {
    build(Plan {
        header: Header::HALF,
        secs: 9.0,
        answers: vec![(3.2, 3000, 3.0)],
        cut_at: None,
        caller: vec![Voice {
            from: 1.0,
            ms: 1400,
            f0: 210.0,
            rms: 1500.0,
            syl: (150, 100),
        }],
        open: vec![(0.1, 3.0), (6.4, 9.0)],
        server: vec![(1.2, 9, 1100 + 1), (2.9, 10, 2800 + 1), (2.95, 11, 0)],
    })
}

/// The synthetic captures by name.
pub fn by_name(name: &str) -> Option<Capture> {
    match name {
        "bot_only" => Some(bot_only()),
        "barge" => Some(barge()),
        "half" => Some(half()),
        "loopback" => Some(loopback()),
        _ => None,
    }
}

pub const NAMES: [&str; 4] = ["bot_only", "barge", "half", "loopback"];
