//! Full-duplex echo control (`callaudio::echo`) on the Waveshare board's measured echo path
//! (`crates/audiokit/testdata/epaper-1in54-v2-echo/ir-16k.csv`), at the levels measured on the board:
//! the bot's speech (`question-16k.wav`, as
//! the bring-up's `duplex` bench plays it) reaches the microphone 23.6 dB below what was played
//! (−35 dBFS at volume 100, −43 dBFS at volume 63), the microphone's own noise is −55.5 dBFS,
//! mostly low frequencies.
//!
//! Behind the echo control runs what a call runs (as the bring-up's `duplex` does): the uplink's
//! level control, the call's 80 Hz high-pass, the session's barge-in detector
//! (`VadConfig::barge_in`) and fakegrok's model of the server's detector (mean |x| of 20 ms
//! ≥ 600 for 60 ms).
//!
//! * A user talking over the bot gets through while the bot speaks, at the bench's levels;
//! * so does a short phrase over the first words after a start, before anything is learnt;
//! * the bot alone never does (also with a speaker that distorts much more than the board's).

use audiokit::{
    barge::{BargeEvent, BargeIn},
    filter::DcBlocker,
    vad::{Vad, VadConfig, VadEvent},
};
use callaudio::echo::Echo;

const RATE: usize = 16_000;
const BLOCK: usize = 128;

static FAR: &[u8] = include_bytes!("../../../tools/grokctl/assets/question-16k.wav");
static NEAR: &[u8] = include_bytes!("../../../tools/grokctl/assets/dictation-16k.wav");
static IR: &str = include_str!("../../audiokit/testdata/epaper-1in54-v2-echo/ir-16k.csv");

/// The bot's speech reaches the microphone this far below what was played (board, speech clip,
/// DAC −16 dB, microphone PGA 30 + ADC 18 dB).
const ERL_DB: f32 = 23.6;
/// The microphone's noise with the speaker silent, dBFS.
const ROOM_DBFS: f32 = -55.5;
/// What the speaker is sent at volume 100 (the bench's clip after the volume and the limiter).
const REF_DBFS_100: f32 = -11.6;
/// ... and at volume 63.
const REF_DBFS_63: f32 = -18.3;

fn pcm(wav: &[u8]) -> Vec<f32> {
    let mut i = 12;
    while &wav[i..i + 4] != b"data" {
        i += 8 + u32::from_le_bytes(wav[i + 4..i + 8].try_into().unwrap()) as usize;
    }
    wav[i + 8..]
        .chunks_exact(2)
        .map(|c| f32::from(i16::from_le_bytes([c[0], c[1]])))
        .collect()
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

fn dbfs_to_rms(db: f32) -> f32 {
    32768.0 * 10f32.powf(db / 20.0)
}

/// Level of speech: RMS over its 20 ms frames within 20 dB of the loudest.
fn speech_rms(x: &[f32]) -> f32 {
    let frames: Vec<f32> = x.chunks(320).map(rms).collect();
    let peak = frames.iter().cloned().fold(0.0, f32::max);
    let act: Vec<f32> = frames.into_iter().filter(|&r| r > peak * 0.1).collect();
    (act.iter().map(|r| r * r).sum::<f32>() / act.len() as f32).sqrt()
}

/// `secs` of the bot's speech as sent to the speaker, looped, at `ref_dbfs` (RMS of the clip).
fn bot(secs: f32, ref_dbfs: f32) -> Vec<f32> {
    let x = pcm(FAR);
    let g = dbfs_to_rms(ref_dbfs) / rms(&x);
    (0..(secs * RATE as f32) as usize)
        .map(|i| (x[i % x.len()] * g).clamp(-32768.0, 32767.0))
        .collect()
}

/// The board's speaker at DAC −16 dB, the firmware's setting: a soft clipper with its knee
/// where 15 dB of the bot's echo is linear at volume 100 (measured: 15–16 dB, the echo's
/// distance from the room's noise; 19 dB at volume 63).
const BOARD: f32 = 20_000.0;
/// A speaker that distorts much more: 7 dB of the echo linear at volume 100 (the board at DAC
/// −10 dB, which was measured at 8–11 dB and is not used).
const DISTORTING: f32 = 6_000.0;

/// What the speaker makes of what it is sent: a soft clipper with its knee at `knee`.
fn speaker(x: &[f32], knee: f32) -> Vec<f32> {
    x.iter().map(|v| knee * (v / knee).tanh()).collect()
}

/// The microphone: the speaker's output through the measured echo path, scaled so that the
/// bot's speech arrives [`ERL_DB`] below the reference, plus the room and `near`.
fn microphone(reference: &[f32], knee: f32, near: &[f32], seed: u32) -> Vec<i16> {
    let h: Vec<f32> = IR
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| l.trim().parse().unwrap())
        .collect();
    let s = speaker(reference, knee);
    let mut echo = vec![0.0f32; s.len()];
    for (n, e) in echo.iter_mut().enumerate() {
        *e = h
            .iter()
            .take(n + 1)
            .enumerate()
            .map(|(k, hk)| hk * s[n - k])
            .sum();
    }
    // (the level of the linear echo, so that a distorting speaker is as loud as a clean one)
    let clean: f32 = rms(reference) * 10f32.powf(-ERL_DB / 20.0);
    let g = clean / rms(&echo).max(1e-3);
    // (the room: as this microphone hears it, mostly low frequencies: uniform noise, RMS =
    // amplitude / sqrt 3, through a one-pole low-pass with the board's lag-1 correlation,
    // about 0.9: ~45 zero crossings in 20 ms, as measured)
    let mut seed = seed.wrapping_mul(0x9E37_79B9) | 1;
    let mut uniform = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as f32 / u32::MAX as f32 * 2.0 - 1.0
    };
    let room = dbfs_to_rms(ROOM_DBFS) * 3f32.sqrt();
    let rho = 0.9f32;
    let mut lp = 0.0f32;
    (0..reference.len())
        .map(|i| {
            lp = rho * lp + (1.0 - rho * rho).sqrt() * uniform() * room;
            let v = echo[i] * g + lp + near.get(i).copied().unwrap_or(0.0);
            v.clamp(-32768.0, 32767.0) as i16
        })
        .collect()
}

/// The echo control, block by block, as the audio task runs it.
fn echo_control(echo: &mut Echo, mic: &[i16], reference: &[f32]) -> Vec<i16> {
    gated(echo, mic, reference).0
}

thread_local! {
    /// Times the gate opened for a voice (on this test's thread).
    static OPENS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// [`echo_control`], and for every block that came out whether it passed the gate, and how
/// many blocks had gone in by then (when it could go out).
fn gated(echo: &mut Echo, mic: &[i16], reference: &[f32]) -> (Vec<i16>, Vec<bool>, Vec<usize>) {
    let reference: Vec<i16> = reference.iter().map(|&v| v as i16).collect();
    let (mut out, mut passed, mut at) = (Vec::with_capacity(mic.len()), Vec::new(), Vec::new());
    let mut b = [0i16; BLOCK];
    for (k, (m, r)) in mic.chunks(BLOCK).zip(reference.chunks(BLOCK)).enumerate() {
        echo.push(m, r);
        for e in echo.take_events() {
            if matches!(e, callaudio::echo::GateEvent::Open { .. }) {
                OPENS.with(|o| o.set(o.get() + 1));
            }
        }
        while let Some((n, p)) = echo.pop(&mut b) {
            out.extend_from_slice(&b[..n]);
            passed.push(p);
            at.push(k);
        }
    }
    (out, passed, at)
}

/// The session's barge-in detector over the uplink (as [`detectors`] makes it) while the bot
/// speaks throughout: when it suspected and when it confirmed the caller, ms.
fn barge(out: &[i16]) -> (Vec<u32>, Vec<u32>) {
    let mut up = out.to_vec();
    let mut level = callaudio::uplink::Uplink::new(RATE as u32);
    for b in up.chunks_mut(320) {
        level.process(b);
    }
    DcBlocker::new(RATE as u32, 80).process(&mut up);
    let mut det = BargeIn::new(RATE as u32);
    let (mut suspect, mut confirmed) = (Vec::new(), Vec::new());
    for (k, b) in up.chunks(160).enumerate() {
        match det.process(b, true) {
            Some(BargeEvent::Suspect) => suspect.push(k as u32 * 10 + 10),
            Some(BargeEvent::Confirmed { .. }) => confirmed.push(k as u32 * 10 + 10),
            _ => {}
        }
    }
    (suspect, confirmed)
}

/// What a call does with the uplink (the bring-up's `duplex` does the same): when the session's
/// barge-in detector and fakegrok's model of the server's detector find speech, ms.
fn detectors(out: &[i16]) -> (Vec<u32>, Vec<u32>) {
    let mut up = out.to_vec();
    let mut level = callaudio::uplink::Uplink::new(RATE as u32);
    for b in up.chunks_mut(320) {
        level.process(b);
    }
    DcBlocker::new(RATE as u32, 80).process(&mut up);
    let mut vad = Vad::new(RATE as u32, VadConfig::barge_in());
    let local = up
        .chunks(160)
        .enumerate()
        .filter(|(_, b)| vad.process(b) == Some(VadEvent::SpeechStart))
        .map(|(k, _)| k as u32 * 10)
        .collect();
    let (mut server, mut run, mut speaking, mut quiet) = (Vec::new(), 0u32, false, 0u32);
    for (k, b) in up.chunks_exact(320).enumerate() {
        let mean = b.iter().map(|s| s.unsigned_abs() as u32).sum::<u32>() / 320;
        if mean >= 600 {
            run += 20;
            quiet = 0;
            if !speaking && run >= 60 {
                speaking = true;
                server.push(k as u32 * 20 + 20 - run);
            }
        } else {
            run = 0;
            quiet += 20;
            speaking &= quiet < 300;
        }
    }
    (local, server)
}

/// An echo control that has heard the room and a few seconds of the bot (as after the first
/// answer of a call: the canceller's filter and the gate's room carry over from call to call).
fn warmed_up(ref_dbfs: f32) -> Echo {
    let mut echo = Echo::new(RATE as u32);
    let quiet = vec![0.0; RATE];
    echo_control(&mut echo, &microphone(&quiet, BOARD, &[], 1), &quiet);
    let reference = bot(6.0, ref_dbfs);
    echo_control(
        &mut echo,
        &microphone(&reference, BOARD, &[], 2),
        &reference,
    );
    echo
}

/// The bench's user: 150 Hz and its harmonics to 3 kHz (`duplex SECS VOL USER_DBFS`), or a
/// recording of a person dictating, at `dbfs` (RMS while speaking), from `at` s for `secs`.
fn user(len: usize, at: f32, secs: f32, dbfs: f32, recorded: bool) -> (Vec<f32>, f32) {
    let target = dbfs_to_rms(dbfs);
    let n = (secs * RATE as f32) as usize;
    let (v, onset) = if recorded {
        let x = pcm(NEAR);
        let x: Vec<f32> = x.into_iter().take(n).collect();
        let g = target / speech_rms(&x);
        // (the recording starts with a short silence: the onset is its first loud frame)
        let first = x
            .chunks(160)
            .position(|c| rms(c) * g > target * 0.3)
            .unwrap();
        (
            x.iter().map(|s| s * g).collect::<Vec<_>>(),
            first as f32 * 0.01,
        )
    } else {
        let v = (0..n)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                let s: f32 = (1..=20)
                    .map(|h| (std::f32::consts::TAU * 150.0 * h as f32 * t).sin() / h as f32)
                    .sum();
                s / 0.893 * target
            })
            .collect();
        (v, 0.0)
    };
    let start = (at * RATE as f32) as usize;
    let mut near = vec![0.0f32; len];
    for (k, s) in v.into_iter().enumerate() {
        if let Some(m) = near.get_mut(start + k) {
            *m = s;
        }
    }
    (near, at + onset)
}

/// The bot speaks for 5 s (its clip pauses from 1.8 to 2.25 s and from 4.3 s on), the user
/// talks over it from 2.4 s on: when (ms after the onset of the user's voice) the session's
/// barge-in detector and the server's detector find speech while the bot still speaks.
fn barge_in(ref_dbfs: f32, user_dbfs: f32, recorded: bool) -> (Option<u32>, Option<u32>) {
    let mut echo = warmed_up(ref_dbfs);
    let reference = bot(5.0, ref_dbfs);
    let (near, onset) = user(reference.len(), 2.4, 2.5, user_dbfs, recorded);
    let mic = microphone(&reference, BOARD, &near, 3);
    let out = echo_control(&mut echo, &mic, &reference);
    let (local, server) = detectors(&out);
    let on = (onset * 1000.0) as u32;
    // (found before the bot's pause at 4.3 s, or not at all)
    let after = |v: Vec<u32>| {
        v.into_iter()
            .find(|&t| t + 100 >= on)
            .filter(|&t| t < 4300)
            .map(|t| t.saturating_sub(on))
    };
    (after(local), after(server))
}

#[test]
fn a_voice_over_the_bot_reaches_both_detectors_at_the_benchs_levels() {
    for (vol, ref_dbfs) in [(100, REF_DBFS_100), (63, REF_DBFS_63)] {
        for user_dbfs in [-30.0, -35.0, -40.0] {
            let (local, server) = barge_in(ref_dbfs, user_dbfs, false);
            println!(
                "volume {vol}, voice {user_dbfs} dBFS: session {local:?} ms, server {server:?} ms"
            );
            // (the gate opens after 120 ms above its threshold; the detectors need 60-80 ms)
            for (who, t) in [("session", local), ("server", server)] {
                let t = t.unwrap_or_else(|| {
                    panic!(
                        "volume {vol}, voice {user_dbfs} dBFS: the {who}'s detector never found it"
                    )
                });
                assert!(
                    t <= 400,
                    "volume {vol}, voice {user_dbfs} dBFS: the {who}'s detector after {t} ms"
                );
            }
        }
    }
}

/// A recorded voice (syllables, pauses between words) is harder: where it is well below the
/// bot's loudest syllables the canceller's suppressor and the gate keep it out, so it gets
/// through between them. At −30 and −35 dBFS that is within about a second.
#[test]
fn a_recorded_voice_over_the_bot_gets_through_while_the_bot_speaks() {
    for (vol, ref_dbfs) in [(100, REF_DBFS_100), (63, REF_DBFS_63)] {
        for user_dbfs in [-30.0, -35.0] {
            let (local, server) = barge_in(ref_dbfs, user_dbfs, true);
            println!("volume {vol}, recorded voice {user_dbfs} dBFS: session {local:?} ms, server {server:?} ms");
            let t = local.into_iter().chain(server).min();
            let t = t.unwrap_or_else(|| {
                panic!("volume {vol}, recorded voice {user_dbfs} dBFS: never found")
            });
            assert!(
                t <= 1200,
                "volume {vol}, recorded voice {user_dbfs} dBFS: after {t} ms"
            );
        }
    }
}

/// The first answer after a start, with a speaker the microphone hardly hears: the canceller has
/// next to nothing to learn from, and the gate starts from its pessimistic coupling. A phrase of
/// 1.2 s over the bot's first words must be found before it ends.
#[test]
fn a_short_phrase_over_the_first_words_after_a_start_is_found() {
    for (vol, ref_dbfs) in [(100, REF_DBFS_100), (63, REF_DBFS_63)] {
        for user_dbfs in [-30.0, -35.0] {
            let mut echo = Echo::new(RATE as u32);
            let quiet = vec![0.0; RATE];
            echo_control(&mut echo, &microphone(&quiet, BOARD, &[], 1), &quiet);
            let reference = bot(5.0, ref_dbfs);
            let (near, onset) = user(reference.len(), 0.75, 1.2, user_dbfs, true);
            let mic = microphone(&vec![0.0; reference.len()], BOARD, &near, 3);
            let (local, _) = detectors(&echo_control(&mut echo, &mic, &reference));
            let on = (onset * 1000.0) as u32;
            let t = local
                .into_iter()
                .find(|&t| t + 100 >= on)
                .map(|t| t.saturating_sub(on));
            println!("volume {vol}, voice {user_dbfs} dBFS: session {t:?} ms");
            assert!(
                t.is_some_and(|t| t <= 1000),
                "volume {vol}, voice {user_dbfs} dBFS: {t:?} ms"
            );
        }
    }
}

/// The owner's rule: the bot never interrupts itself. 20 s of the bot alone after a start at
/// both volumes, with a clean and with a distorting speaker: neither detector fires.
#[test]
fn the_bot_alone_never_reaches_a_detector() {
    for (vol, ref_dbfs) in [(100, REF_DBFS_100), (63, REF_DBFS_63)] {
        for knee in [BOARD, DISTORTING] {
            let mut echo = Echo::new(RATE as u32);
            // the room, then the bot (a cold start, as the first call after a restart: the
            // gate's pessimistic coupling, the canceller adapting, the microphone muted for its
            // first 140 ms while it settles, the reference carrying a few LSBs of noise), then
            // 20 s more of it
            let quiet: Vec<f32> = (0..RATE).map(|i| [3.0, -2.0, 4.0, -3.0][i % 4]).collect();
            let mut mic = microphone(&quiet, BOARD, &[], 4);
            mic[..RATE * 140 / 1000].fill(0);
            let mut out = echo_control(&mut echo, &mic, &quiet);
            let reference = bot(25.0, ref_dbfs);
            OPENS.with(|o| o.set(0));
            let (bot_out, _, _) =
                gated(&mut echo, &microphone(&reference, knee, &[], 5), &reference);
            out.extend(bot_out);
            let (local, server) = detectors(&out);
            let (suspects, confirmed) = barge(&out);
            let confirmed: Vec<_> = confirmed.into_iter().filter(|&t| t > 700).collect();
            println!(
                "volume {vol}, knee {knee}: the gate opened {} times, {} suspicions, confirmed at {confirmed:?}",
                OPENS.with(|o| o.get()),
                suspects.iter().filter(|&&t| t > 700).count()
            );
            assert!(
                confirmed.is_empty(),
                "volume {vol}, knee {knee}: the bot cut itself off at {confirmed:?} ms"
            );
            // (the first 0.7 s: the level control's start, before anything plays)
            let local: Vec<_> = local.into_iter().filter(|&t| t > 700).collect();
            let server: Vec<_> = server.into_iter().filter(|&t| t > 700).collect();
            assert!(
                local.is_empty() && server.is_empty(),
                "volume {vol}, speaker's knee at {knee}: the bot interrupted itself (session at {local:?} ms, server at {server:?} ms)"
            );
        }
    }
}

/// The onset: the share of the caller's first `ms` (energy) that reached the uplink as it was
/// heard, not as comfort noise; when it reached it (ms after the onset, wall clock: what
/// waited in the gate's look-ahead goes out late); and when the session suspected and
/// confirmed the caller (ms after the onset, wall clock).
struct Onset {
    kept200: f32,
    kept400: f32,
    first: Option<usize>,
    delay_ms: usize,
    suspect: Option<u32>,
    confirmed: Option<u32>,
}

fn onset(vol: f32, near: &[f32], on: usize) -> Onset {
    let mut echo = warmed_up(vol);
    let reference = bot(5.0, vol);
    let mic = microphone(&reference, BOARD, near, 3);
    let (out, passed, at) = gated(&mut echo, &mic, &reference);
    let s0 = on * 16;
    let frac = |ms: usize| {
        let (mut all, mut got) = (0.0f32, 0.0f32);
        for i in s0..s0 + ms * 16 {
            let e = near[i] * near[i];
            all += e;
            // (the canceller's output is one block late)
            if passed.get((i + BLOCK) / BLOCK) == Some(&true) {
                got += e;
            }
        }
        got / all.max(1e-9)
    };
    // wall clock of a sample of the output: when its block went out
    let wall = |i: usize| at.get(i / BLOCK).map_or(i, |k| (k + 1) * BLOCK);
    let first = (s0 / BLOCK + 1..passed.len())
        .find(|&k| passed[k])
        .map(|k| (wall(k * BLOCK) / 16).saturating_sub(on));
    let delay_ms = at
        .iter()
        .enumerate()
        .map(|(k, &a)| a - k)
        .max()
        .unwrap_or(0)
        * 8;
    let (suspect, confirmed) = barge(&out);
    let after = |v: Vec<u32>| {
        v.into_iter()
            .find(|&t| t as usize >= on)
            .map(|t| (wall(t as usize * 16 - 1) / 16) as u32 - on as u32)
    };
    Onset {
        kept200: frac(200),
        kept400: frac(400),
        first,
        delay_ms,
        suspect: after(suspect),
        confirmed: after(confirmed),
    }
}

/// What a voice over the bot loses at its start (before 2026-12-13: the gate needed 120 ms in a
/// row over its threshold and replaced what it weighed by comfort noise: of the first 200 ms
/// nothing passed, of the first 400 ms 41 % at −30 dBFS and nothing at −35 and −40 dBFS). Now
/// the gate tolerates the dips between syllables, and what it weighs waits in its look-ahead.
#[test]
fn the_start_of_a_voice_over_the_bot_is_kept() {
    for (vol, r) in [(100, REF_DBFS_100), (63, REF_DBFS_63)] {
        for db in [-30.0, -35.0, -40.0] {
            let (near, on) = user(RATE * 5, 2.4, 2.5, db, true);
            let o = onset(r, &near, (on * 1000.0).round() as usize);
            println!(
                "volume {vol}, recorded voice {db} dBFS: kept {:.0} % of the first 200 ms, {:.0} % of 400 ms; went out {:?} ms after its start (held up to {} ms); the session suspected it after {:?} ms, confirmed after {:?} ms",
                o.kept200 * 100.0,
                o.kept400 * 100.0,
                o.first,
                o.delay_ms,
                o.suspect,
                o.confirmed
            );
            assert!(
                o.kept200 > 0.8 && o.kept400 > 0.9,
                "volume {vol}, {db} dBFS: kept {} / {}",
                o.kept200,
                o.kept400
            );
            assert!(o.delay_ms <= 240);
            let confirmed = o.confirmed.expect("never confirmed");
            assert!(
                confirmed <= 800,
                "volume {vol}, {db} dBFS: confirmed after {confirmed} ms"
            );
        }
    }
}

/// 300 ms of broadband noise (a rustle, a door) over the bot, at −44 to −30 dBFS: the session
/// may suspect it (and duck the bot for a moment), but never cuts the bot off for it (before
/// 2026-12-13 its detector cut the bot at −40 dBFS 200 ms into the burst).
#[test]
fn a_burst_of_noise_over_the_bot_does_not_cut_it() {
    for (vol, r) in [(100, REF_DBFS_100), (63, REF_DBFS_63)] {
        for db in [-44.0f32, -40.0, -36.0, -32.0, -30.0] {
            let mut x = 891u32;
            let mut near = vec![0.0; RATE * 5];
            for v in &mut near[3 * RATE..3 * RATE + RATE * 3 / 10] {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                *v = (x as f32 / u32::MAX as f32 * 2.0 - 1.0) * 3f32.sqrt() * dbfs_to_rms(db);
            }
            let o = onset(r, &near, 3000);
            println!(
                "volume {vol}, noise {db} dBFS: passed after {:?} ms, suspected after {:?} ms, confirmed {:?}",
                o.first, o.suspect, o.confirmed
            );
            assert_eq!(
                o.confirmed, None,
                "volume {vol}, noise at {db} dBFS cut the bot"
            );
        }
    }
}
