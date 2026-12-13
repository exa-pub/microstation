//! Turn manager: scripted half-duplex calls, and a simulated room for the full-duplex mode
//! without echo cancellation (speaker -> delay and attenuation -> microphone, plus room noise
//! and a user who talks over the bot).

use audiokit::level::rms;
use audiokit::synth::{mix, noise, scaled, speech, NoiseKind};
use audiokit::turn::{
    Duplex, InterruptReason, MicAction, TurnConfig, TurnEvent, TurnManager, TurnState,
};

fn drain(t: &mut TurnManager) -> Vec<TurnEvent> {
    std::iter::from_fn(|| t.poll()).collect()
}

fn frame() -> [i16; 160] {
    [1000; 160]
}

#[test]
fn half_duplex_turns() {
    let mut t = TurnManager::new(TurnConfig::new(Duplex::Half, 16_000));
    assert_eq!(t.state(), TurnState::Idle);
    assert!(!t.mic_wanted());
    assert_eq!(t.mic(0, &mut frame()), MicAction::Drop, "no call, no audio");
    t.start(100);
    assert_eq!(drain(&mut t), [TurnEvent::State(TurnState::Listening)]);
    assert!(t.mic_wanted());
    assert_eq!(t.mic(110, &mut frame()), MicAction::Send);

    // The user talks, the server answers.
    t.user_speech_started(500);
    t.user_speech_stopped(1500);
    assert_eq!(
        drain(&mut t),
        [
            TurnEvent::State(TurnState::UserSpeaking),
            TurnEvent::State(TurnState::Thinking)
        ]
    );
    assert_eq!(
        t.mic(1600, &mut frame()),
        MicAction::Send,
        "the microphone stays open until the reply starts"
    );
    t.bot_audio(2000);
    assert_eq!(drain(&mut t), [TurnEvent::State(TurnState::BotSpeaking)]);
    assert!(!t.mic_wanted(), "the board switches to the speaker");
    let mut f = frame();
    assert_eq!(t.mic(2010, &mut f), MicAction::Drop);
    assert_eq!(f, frame(), "dropped frames are not modified");
    // Late news about speech heard before the switch changes nothing.
    t.user_speech_started(2020);
    assert_eq!(t.state(), TurnState::BotSpeaking);

    // Audio keeps arriving and playing; the reply ends; the speaker drains.
    for ms in (2000..4000).step_by(20) {
        t.bot_audio(ms);
        t.playback(ms, 4800, false, 3000);
    }
    t.bot_done(4000);
    t.playback(4010, 2400, false, 3000);
    assert!(drain(&mut t).is_empty(), "still playing");
    t.playback(4030, 0, true, 0);
    assert!(
        drain(&mut t).is_empty(),
        "the drain guard waits for audio in transit"
    );
    t.playback(4070, 0, true, 0);
    assert_eq!(
        drain(&mut t),
        [
            TurnEvent::PlaybackDone,
            TurnEvent::State(TurnState::Listening)
        ]
    );
    assert!(t.mic_wanted());
    // Hold-off: the first 150 ms after the speaker stopped are not sent.
    assert_eq!(t.mic(4100, &mut frame()), MicAction::Drop);
    assert_eq!(t.mic(4215, &mut frame()), MicAction::Drop);
    assert_eq!(t.mic(4220, &mut frame()), MicAction::Send);
    // Only one PlaybackDone per reply.
    t.playback(4300, 0, true, 0);
    assert!(drain(&mut t).is_empty());
}

#[test]
fn half_duplex_tap_to_interrupt() {
    let mut t = TurnManager::new(TurnConfig::new(Duplex::Half, 16_000));
    t.start(0);
    t.tap(10);
    assert_eq!(
        drain(&mut t),
        [TurnEvent::State(TurnState::Listening)],
        "a tap while listening does nothing"
    );
    t.bot_audio(1000);
    t.playback(1010, 9600, false, 4000);
    t.tap(1500);
    assert_eq!(
        drain(&mut t),
        [
            TurnEvent::State(TurnState::BotSpeaking),
            TurnEvent::Interrupt(InterruptReason::Tap),
            TurnEvent::State(TurnState::Listening)
        ]
    );
    assert!(t.mic_wanted());
    assert_eq!(
        t.mic(1600, &mut frame()),
        MicAction::Drop,
        "hold-off after the cut"
    );
    assert_eq!(t.mic(1660, &mut frame()), MicAction::Send);
    // The cancelled reply's end and the flushed speaker produce no further events.
    t.bot_done(1700);
    t.playback(1710, 0, true, 0);
    assert!(drain(&mut t).is_empty());
    // The next reply works as usual.
    t.bot_audio(3000);
    t.bot_done(3100);
    t.playback(3200, 0, true, 0);
    assert_eq!(
        drain(&mut t),
        [
            TurnEvent::State(TurnState::BotSpeaking),
            TurnEvent::PlaybackDone,
            TurnEvent::State(TurnState::Listening)
        ]
    );
}

#[test]
fn a_reply_that_never_ends_does_not_keep_the_microphone_shut() {
    let mut t = TurnManager::new(TurnConfig::new(Duplex::Half, 16_000));
    t.start(0);
    t.bot_audio(1000);
    for ms in (1000..2000).step_by(20) {
        t.playback(ms, 100, false, 2000);
    }
    // The audio ran out, `bot_done` never came (lost event, stalled server).
    for ms in (2000..3400).step_by(20) {
        t.playback(ms, 0, true, 0);
        assert_eq!(t.state(), TurnState::BotSpeaking, "at {ms}");
    }
    t.playback(3500, 0, true, 0);
    assert_eq!(t.state(), TurnState::Listening);
    assert!(!drain(&mut t).contains(&TurnEvent::PlaybackDone));
    // More audio of the same reply simply resumes it.
    t.bot_audio(3600);
    assert_eq!(t.state(), TurnState::BotSpeaking);
}

#[test]
fn replies_without_audio_and_stop() {
    let mut t = TurnManager::new(TurnConfig::new(Duplex::Half, 16_000));
    t.start(0);
    t.user_speech_started(10);
    t.user_speech_stopped(20);
    // A reply that is only a tool call: back to listening, nothing was played.
    t.bot_done(30);
    assert_eq!(t.state(), TurnState::Listening);
    t.playback(100, 0, true, 0);
    assert!(!drain(&mut t).contains(&TurnEvent::PlaybackDone));
    t.stop();
    assert_eq!(drain(&mut t), [TurnEvent::State(TurnState::Idle)]);
    t.bot_audio(200);
    t.user_speech_started(200);
    assert_eq!(t.state(), TurnState::Idle);
    // The event queue is bounded: old state changes give way, interrupts survive.
    t.start(300);
    t.bot_audio(310);
    t.tap(320);
    for i in 0..20 {
        t.user_speech_started(400 + i * 10);
        t.user_speech_stopped(405 + i * 10);
    }
    let events = drain(&mut t);
    assert!(events.len() <= 6);
    assert!(events.contains(&TurnEvent::Interrupt(InterruptReason::Tap)));
    assert_eq!(events.last(), Some(&TurnEvent::State(TurnState::Thinking)));
}

#[test]
fn full_duplex_with_echo_cancellation_passes_everything() {
    let mut t = TurnManager::new(TurnConfig::new(Duplex::Full, 24_000));
    t.start(0);
    assert_eq!(drain(&mut t), [TurnEvent::State(TurnState::Listening)]);
    t.bot_audio(100);
    t.playback(110, 1000, false, 5000);
    let mut f = frame();
    assert_eq!(t.mic(120, &mut f), MicAction::Send);
    assert_eq!(f, frame());
    assert!(t.mic_wanted());
    // The server's own detector hears the user over the bot.
    t.user_speech_started(500);
    assert_eq!(
        drain(&mut t),
        [
            TurnEvent::State(TurnState::BotSpeaking),
            TurnEvent::Interrupt(InterruptReason::BargeIn),
            TurnEvent::State(TurnState::UserSpeaking)
        ]
    );
    t.tap(600);
    assert!(drain(&mut t).is_empty());
}

// ---------------------------------------------------------------------------------------------
// A simulated room for the mode without echo cancellation
// ---------------------------------------------------------------------------------------------

const RATE: usize = 16_000;
const BLOCK: usize = 160; // 10 ms

struct Room {
    /// Speaker-to-microphone gain (linear) and delay.
    coupling: f32,
    delay_ms: usize,
    noise_rms: u16,
}

struct Outcome {
    /// Per 10 ms block: what `mic()` said.
    actions: Vec<MicAction>,
    events: Vec<(usize, TurnEvent)>,
    /// What would have been sent to the server.
    sent: Vec<i16>,
    coupling_db: f32,
}

/// Plays `bot` (starting at `bot_at_ms`) through the room while `user` talks into the
/// microphone, for `total_ms`.
fn simulate(
    cfg: TurnConfig,
    room: &Room,
    bot: &[i16],
    bot_at_ms: usize,
    user: &[i16],
    total_ms: usize,
) -> Outcome {
    let n = total_ms * RATE / 1000;
    let mut speaker = vec![0i16; n];
    let mut t = TurnManager::new(cfg);
    let mut out = Outcome {
        actions: Vec::new(),
        events: Vec::new(),
        sent: Vec::new(),
        coupling_db: 0.0,
    };
    let mut mic_signal = noise(NoiseKind::Pink, RATE as u32, 5, n, room.noise_rms);
    mix(&mut mic_signal, 0, &user[..user.len().min(n)]);
    t.start(0);
    let bot_start = bot_at_ms * RATE / 1000;
    let mut bot_pos = 0usize;
    let mut cut = false;
    let mut done_sent = false;
    for block in 0..n / BLOCK {
        let now = (block * 10) as u64;
        let at = block * BLOCK;
        // Network: reply audio arrives in real time.
        let playing = at >= bot_start && bot_pos < bot.len() && !cut;
        if playing {
            t.bot_audio(now);
            let end = (bot_pos + BLOCK).min(bot.len());
            speaker[at..at + end - bot_pos].copy_from_slice(&bot[bot_pos..end]);
            bot_pos = end;
        } else if at >= bot_start && !cut && !done_sent {
            t.bot_done(now);
            done_sent = true;
        }
        // Speaker path report.
        t.playback(
            now,
            if playing { bot.len() - bot_pos } else { 0 },
            !playing,
            rms(&speaker[at..at + BLOCK]),
        );
        // Microphone: room noise + user + echo of what the speaker played `delay` ago.
        let delay = room.delay_ms * RATE / 1000;
        let mut mic = [0i16; BLOCK];
        mic.copy_from_slice(&mic_signal[at..at + BLOCK]);
        if at >= delay {
            mix(
                &mut mic,
                0,
                &scaled(&speaker[at - delay..at - delay + BLOCK], room.coupling),
            );
        }
        let action = t.mic(now, &mut mic);
        out.actions.push(action);
        match action {
            MicAction::Send | MicAction::Silence => out.sent.extend_from_slice(&mic),
            MicAction::Drop => out.sent.extend_from_slice(&[0; BLOCK]),
        }
        while let Some(e) = t.poll() {
            if matches!(e, TurnEvent::Interrupt(_)) {
                // The caller flushes the speaker and cancels the reply.
                cut = true;
            }
            out.events.push((block * 10, e));
        }
    }
    out.coupling_db = t.coupling_db();
    out
}

fn interrupts(o: &Outcome) -> Vec<usize> {
    o.events
        .iter()
        .filter(|e| matches!(e.1, TurnEvent::Interrupt(InterruptReason::BargeIn)))
        .map(|e| e.0)
        .collect()
}

#[test]
fn no_aec_the_bots_own_voice_never_reaches_the_server() {
    // 6 s of bot speech at -20 dBFS through rooms from a tight enclosure (-3 dB) to a distant
    // microphone (-26 dB), with short and long acoustic delays.
    let bot = speech(RATE as u32, 31, 14, 3300, 0, 0).samples;
    let bot = &bot[..bot.len().min(6 * RATE)];
    for coupling_db in [-3.0f32, -12.0, -26.0] {
        for delay_ms in [10usize, 60, 120] {
            let room = Room {
                coupling: 10f32.powf(coupling_db / 20.0),
                delay_ms,
                noise_rms: 40,
            };
            let total = 1000 + bot.len() * 1000 / RATE + 1500;
            let o = simulate(
                TurnConfig::new(Duplex::FullNoAec, RATE as u32),
                &room,
                bot,
                1000,
                &[],
                total,
            );
            assert!(
                interrupts(&o).is_empty(),
                "{coupling_db} dB / {delay_ms} ms: the bot interrupted itself at {:?}",
                interrupts(&o)
            );
            // Before the reply the microphone is open.
            assert!(o.actions[..95].iter().all(|a| *a == MicAction::Send));
            // While the echo is present nothing but silence and room noise is sent.
            let from = 1000 * RATE / 1000;
            let to = from + bot.len() + (delay_ms + 150) * RATE / 1000;
            let leaked = rms(&o.sent[from..to]);
            assert!(
                leaked <= 60,
                "{coupling_db} dB / {delay_ms} ms: echo leaked, rms {leaked}"
            );
            // After the reply (and the echo tail) the microphone is open again.
            assert_eq!(o.actions.last(), Some(&MicAction::Send));
            assert!(o.events.iter().any(|e| e.1 == TurnEvent::PlaybackDone));
            assert_eq!(
                o.events.last().unwrap().1,
                TurnEvent::State(TurnState::Listening)
            );
            // The coupling estimate moved from the pessimistic start towards the truth and
            // stayed at or above it (never optimistic by more than the margin allows).
            assert!(
                o.coupling_db < -1.0 || coupling_db > -4.0,
                "{coupling_db} dB: estimate {} dB",
                o.coupling_db
            );
            assert!(
                o.coupling_db > coupling_db - 8.0,
                "{coupling_db} dB: estimate {} dB fell too far",
                o.coupling_db
            );
        }
    }
}

#[test]
fn no_aec_barge_in_when_the_user_talks_over_the_bot() {
    let bot = speech(RATE as u32, 31, 20, 3300, 0, 0).samples;
    let room = Room {
        coupling: 0.25,
        delay_ms: 40,
        noise_rms: 40,
    }; // echo at about -32 dBFS
    let cfg = TurnConfig::new(Duplex::FullNoAec, RATE as u32);
    // The user starts 4 s into the reply, 15 dB above the echo.
    let user_at = 5000;
    let mut delays = Vec::new();
    for seed in 0..8u32 {
        let user = speech(RATE as u32, 200 + seed, 4, 4600, user_at as u32, 0);
        let o = simulate(cfg, &room, &bot, 1000, &user.samples, 9000);
        let hits = interrupts(&o);
        assert_eq!(hits.len(), 1, "seed {seed}: {hits:?}");
        let word_at = user.span().0 * 1000 / RATE;
        assert!(
            hits[0] >= word_at,
            "seed {seed}: interrupt at {} before the user spoke at {word_at}",
            hits[0]
        );
        let late = hits[0] - word_at;
        delays.push(late);
        // A soft first syllable can pass unnoticed; the next loud one triggers.
        assert!(
            late <= 1000,
            "seed {seed}: barge-in {late} ms after the user started"
        );
        // From then on the microphone audio passes, although the echo tail is still there.
        let from_block = hits[0] / 10;
        assert!(
            o.actions[from_block..]
                .iter()
                .all(|a| *a == MicAction::Send),
            "seed {seed}"
        );
        let idx = o
            .events
            .iter()
            .position(|e| matches!(e.1, TurnEvent::Interrupt(_)))
            .unwrap();
        assert_eq!(
            o.events[idx + 1].1,
            TurnEvent::State(TurnState::UserSpeaking)
        );
        // Before it, nothing leaked.
        assert!(rms(&o.sent[RATE..word_at * RATE / 1000]) <= 60);
    }
    println!(
        "barge-in without AEC (user 15 dB above the echo): detected {:?} ms after the user started",
        delays
    );
    delays.sort_unstable();
    assert!(
        delays[delays.len() / 2] <= 200,
        "median {} ms",
        delays[delays.len() / 2]
    );
}

#[test]
fn no_aec_limits_a_quiet_user_does_not_get_through() {
    // Honest limit: someone talking at the level of the echo cannot interrupt (they must tap).
    let bot = speech(RATE as u32, 31, 20, 3300, 0, 0).samples;
    let room = Room {
        coupling: 0.5,
        delay_ms: 40,
        noise_rms: 40,
    }; // loud echo: -26 dBFS
    let user = speech(RATE as u32, 300, 4, 1650, 5000, 0); // same level as the echo
    let o = simulate(
        TurnConfig::new(Duplex::FullNoAec, RATE as u32),
        &room,
        &bot,
        1000,
        &user.samples,
        9000,
    );
    assert!(interrupts(&o).is_empty());
    // And early in the first reply, before the coupling is learned, even 15 dB over the echo is
    // not enough with the pessimistic default; a known coupling restores it.
    let room = Room {
        coupling: 0.1,
        delay_ms: 40,
        noise_rms: 40,
    };
    let user = speech(RATE as u32, 301, 4, 1900, 1300, 0);
    let cfg = TurnConfig::new(Duplex::FullNoAec, RATE as u32);
    let o = simulate(cfg, &room, &bot, 1000, &user.samples, 3000);
    assert!(interrupts(&o).is_empty(), "{:?}", interrupts(&o));
    let o = simulate(
        TurnConfig {
            initial_coupling_db: -18,
            ..cfg
        },
        &room,
        &bot,
        1000,
        &user.samples,
        3000,
    );
    assert_eq!(interrupts(&o).len(), 1);
}

#[test]
fn no_aec_user_speech_after_the_reply_passes_untouched() {
    let bot = speech(RATE as u32, 31, 3, 3300, 0, 0).samples;
    let room = Room {
        coupling: 0.25,
        delay_ms: 40,
        noise_rms: 40,
    };
    let bot_ms = bot.len() * 1000 / RATE;
    let user_at = 1000 + bot_ms + 600;
    let user = speech(RATE as u32, 400, 3, 3000, user_at as u32, 300);
    let total = user.samples.len() * 1000 / RATE;
    let o = simulate(
        TurnConfig::new(Duplex::FullNoAec, RATE as u32),
        &room,
        &bot,
        1000,
        &user.samples,
        total,
    );
    assert!(interrupts(&o).is_empty());
    let (a, b) = user.span();
    // Every block of the user's words was sent unmodified (compare energy with the clean
    // signal plus the small room noise).
    assert!(o.actions[a / BLOCK..b / BLOCK]
        .iter()
        .all(|x| *x == MicAction::Send));
    let sent = rms(&o.sent[a..b]);
    let clean = rms(&user.samples[a..b]);
    assert!(
        (i32::from(sent) - i32::from(clean)).abs() < 40,
        "{sent} vs {clean}"
    );
}
