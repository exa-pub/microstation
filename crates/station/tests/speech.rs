//! The station speaks: the shell's `say` and the reply to a spoken message, end to end on the
//! host — the station's three tasks on the mock platform against the in-process `fakegrok`
//! (`AiService/TextToSpeech`: PCM beeps as WAV, silent MPEG frames, or a scripted clip) over
//! real TCP, in real time. The mock speaker records what it is given.
//!
//! `STATION_LOG=1` prints the station's log, `CLOUD_ECHO=1` the shell commands.

mod common;

use std::time::{Duration, Instant};

use audiokit::clip::{ClipDecoder, ClipKind};
use fakegrok::chats::ReplyScript;
use fakegrok::computer::{EnqueueSpec, RequestKind, RequestRecord};
use fakegrok::speech::beeps;
use serde_json::{json, Value};
use station::platform::BoardCaps;
use station::settings::Permission;
use stationsim::{log_lines, AudioEvent, Ctl};
use uikit::strings::EN as T;
use uimodel::{Listing, Model};

use common::*;

const MAIN: &str = "bot_grok_main";

/// 50 characters: the emulator answers with 3 s of audio (60 ms a character).
const FOX: &str = "The quick brown fox jumps over the lazy dog today.";

/// `n` characters of text (words of five letters).
fn words(n: usize) -> String {
    let mut text = "seven words ".repeat(n / 12 + 1);
    text.truncate(n);
    // (a text is sent trimmed: no space at its end)
    if text.ends_with(' ') {
        text.pop();
        text.push('s');
    }
    text
}

fn lab_with(caps: BoardCaps, fake: Value) -> Lab {
    let mut config = json!({"reply_delay_ms": 60, "reply_chunk_delay_ms": 25, "voice_pace": 2.0,
        "voice_first_grace_ms": 60_000});
    for (k, v) in fake.as_object().cloned().unwrap_or_default() {
        config[k] = v;
    }
    let lab = Lab::with(caps, config, Permission::Always);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let seed = json!({
        "reset": true, "main_agent_id": MAIN,
        "agents": [
            {"agent_id": MAIN, "name": "Grok", "title": "Your main bot", "role": "main", "voice_id": "ara",
             "avatar_shape": "blob", "avatar_color": "violet",
             "last_message_preview": "Hello", "last_activity_at_ms": now - 3_600_000,
             "rows": [{"body": {"kind": "send-message", "timestampMs": now - 3_600_000,
                                "message": {"type": "text", "content": "Hello"}}}]},
        ],
    });
    lab.fake
        .seed_chats(serde_json::from_value(seed).expect("seed spec"))
        .expect("seeded");
    lab
}

fn log_mark() -> usize {
    log_lines().len()
}

async fn wait_logged(c: &Ctl<'_>, from: usize, needle: &str) -> String {
    let mut found = None;
    let ok = c
        .wait_until(30_000, || {
            found = log_lines()[from..]
                .iter()
                .find(|l| l.contains(needle))
                .cloned();
            found.is_some()
        })
        .await;
    if !ok {
        let log = log_lines();
        panic!(
            "no log line {needle:?} within 30 s; the log ends: {:#?}",
            &log[log.len().saturating_sub(25)..]
        );
    }
    found.unwrap()
}

/// Tap what the glass says (the Core2).
async fn press(c: &Ctl<'_>, text: &str) {
    assert!(
        c.wait_text(text, 8000).await,
        "{text:?} is not on the glass"
    );
    assert!(c.tap_text(text).await);
}

/// Sign in, wait for the computer channel, open the chat of the bot (Core2: key A, a tap).
async fn to_chat(lab: &Lab, c: &Ctl<'_>) {
    lab.sign_in(c, false).await;
    lab.machine().await;
    let log = log_mark();
    assert!(c.wait_text(T.home_chats, 5000).await);
    c.key(station::platform::Key::A, 80).await;
    wait_logged(c, log, "ui: route Bots").await;
    assert!(
        c.wait_until(20_000, || main_bot(c).is_some()).await,
        "the bots list"
    );
    c.settle(3000).await;
    press(c, "Grok").await;
    wait_logged(c, log, "ui: route Chat").await;
    c.settle(3000).await;
}

/// The UI handle of the bot, from the list the station sent to its UI.
fn main_bot(c: &Ctl<'_>) -> Option<u32> {
    c.models().into_iter().rev().find_map(|m| match m {
        Model::Bots(Listing::Items(items)) => items.iter().find(|b| b.name == "Grok").map(|b| b.id),
        _ => None,
    })
}

async fn devices_released(c: &Ctl<'_>) {
    let free = c.wait_until(10_000, || devices_free(c)).await;
    assert!(free, "the microphone and the speaker are released");
}

/// The mock drivers' record: one device at a time, and nobody was refused by the drivers.
fn never_both_open(log: &[AudioEvent]) {
    let (mut mic, mut speaker) = (false, false);
    for (i, event) in log.iter().enumerate() {
        match event {
            AudioEvent::MicOpen(_) => {
                assert!(!mic && !speaker, "event {i} of {log:?}");
                mic = true;
            }
            AudioEvent::MicClose => mic = false,
            AudioEvent::SpeakerOpen(_) => {
                assert!(!mic && !speaker, "event {i} of {log:?}");
                speaker = true;
            }
            AudioEvent::SpeakerClose => speaker = false,
            AudioEvent::MicRefused | AudioEvent::SpeakerRefused => {
                panic!("a driver was asked while the other was open: event {i} of {log:?}")
            }
        }
    }
}

/// The speaker's part of the drivers' log (what the microphone does between two `say`s is
/// the "Hey Grok" listener's).
fn speaker_events(log: &[AudioEvent]) -> Vec<AudioEvent> {
    log.iter()
        .copied()
        .filter(|e| matches!(e, AudioEvent::SpeakerOpen(_) | AudioEvent::SpeakerClose))
        .collect()
}

/// Speaker streams so far.
fn streams(c: &Ctl<'_>) -> usize {
    c.world.speaker.borrow().played.len()
}

/// The newest speaker stream: rate, volume, samples.
fn last_stream(c: &Ctl<'_>) -> (u32, u8, Vec<i16>) {
    c.world
        .speaker
        .borrow()
        .played
        .last()
        .cloned()
        .expect("a speaker stream")
}

/// Samples of the stream that is playing now.
fn playing(c: &Ctl<'_>) -> Option<usize> {
    let speaker = c.world.speaker.borrow();
    match speaker.played.last() {
        Some((_, _, samples)) if speaker.active => Some(samples.len()),
        _ => None,
    }
}

/// Queue a shell command without waiting for it. (The station runs one request's command at
/// a time; a command without a time-out of its own is ended after 30 s.)
async fn start(lab: &Lab, command: &str) -> String {
    start_with(lab, command, 0).await
}

/// The same with a time-out after which the command is ended (0: 30 s).
async fn start_with(lab: &Lab, command: &str, timeout_ms: i32) -> String {
    let machine = lab.machine().await;
    let mut spec = EnqueueSpec::shell(command);
    if let RequestKind::Shell {
        timeout_ms: soft, ..
    } = &mut spec.kind
    {
        *soft = timeout_ms;
    }
    lab.fake.enqueue(&machine, spec).expect("enqueue")
}

/// Wait for a queued command (longer than `Lab::done` does).
async fn finished(lab: &Lab, id: &str, secs: u64) -> RequestRecord {
    let id = id.to_string();
    lab.on_fake(move |h, f| h.block_on(f.wait_request(&id, Duration::from_secs(secs))))
        .await
        .expect("the request completes")
}

/// A command that must fail with exit status 1 and this line on stderr.
async fn refused(lab: &Lab, command: &str, message: &str) {
    let r = lab.sh(command).await;
    assert_eq!(
        (r.exit_code, r.stderr.as_str(), r.stdout.as_str()),
        (Some(1), message, ""),
        "{command}: {r:?}"
    );
}

/// `played` is `clip`, sample for sample, behind the silence the speaker gets while the
/// playout collects its first 200 ms and the 8 ms fade-in, with at most a short tail after
/// it. Returns where the clip begins.
fn played_exactly(clip: &[i16], played: &[i16], rate: u32) -> usize {
    let skip = (rate / 50) as usize;
    // (found by a piece of it that is not silence)
    let at = clip
        .iter()
        .position(|s| s.unsigned_abs() > 1000)
        .unwrap_or(skip)
        .max(skip);
    let probe = &clip[at..(at + rate as usize / 4).min(clip.len())];
    let lead = (0..rate as usize)
        .find(|&lag| played.get(lag + at..lag + at + probe.len()) == Some(probe))
        .unwrap_or_else(|| panic!("the clip is not in what the speaker played"));
    assert!(
        lead <= rate as usize * 4 / 10,
        "{lead} samples of silence first"
    );
    assert!(
        played.len() >= lead + clip.len(),
        "{} samples played of a clip of {} (after {lead})",
        played.len(),
        clip.len()
    );
    let first_difference = (skip..clip.len()).find(|&i| played[lead + i] != clip[i]);
    assert_eq!(first_difference, None, "of {} samples", clip.len());
    let tail = played.len() - lead - clip.len();
    assert!(tail <= rate as usize / 20, "{tail} samples after the clip");
    lead
}

/// What the station's decoder makes of an encoded clip.
fn decoded(clip: &[u8]) -> (u32, Vec<i16>) {
    let mut decoder = ClipDecoder::new();
    let mut out = vec![0i16; ClipDecoder::MIN_OUT];
    let (mut pos, mut pcm) = (0, Vec::new());
    while pos < clip.len() {
        let (used, made) = decoder.decode(&clip[pos..], &mut out).expect("decodes");
        pos += used;
        pcm.extend_from_slice(&out[..made]);
        if used == 0 && made == 0 {
            break;
        }
    }
    loop {
        let made = decoder.finish(&mut out).expect("decodes");
        if made == 0 {
            break;
        }
        pcm.extend_from_slice(&out[..made]);
    }
    let info = decoder.info().expect("a known format");
    assert_eq!((info.kind, info.channels), (ClipKind::Mp3, 1));
    (info.sample_rate, pcm)
}

fn real_mp3() -> Vec<u8> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../audiokit/tests/data/speech_24k_mono_64k.mp3"
    );
    std::fs::read(path).expect("the MP3 fixture of crates/audiokit")
}

// ------------------------------------------------------------------------------------------
// 1: `say` while the station is idle

fn say_plays_the_clip(caps: BoardCaps) {
    let lab = lab_with(caps, json!({"tts_format": "wav"}));
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        let before = streams(c);

        // ---- PCM from the service: what the speaker gets is the clip itself
        let log = log_mark();
        let t0 = Instant::now();
        let out = lab.ok(&format!("say '  {FOX}  '")).await;
        let took = t0.elapsed();
        assert_eq!(out, "");
        assert!(
            took >= Duration::from_millis(2900),
            "`say` returns when the 3 s have been played, not after {took:?}"
        );
        devices_released(c).await;
        assert_eq!(streams(c), before + 1, "one stream");
        let (rate, volume, played) = last_stream(c);
        assert_eq!(rate, 24_000, "the clip's own rate");
        assert_eq!(
            volume,
            c.shared.volume.load(std::sync::atomic::Ordering::Relaxed),
            "the volume of the settings"
        );
        played_exactly(&beeps(24_000, 3000), &played, rate);
        let sent = lab.fake.tts_requests();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0]["text"], FOX, "the arguments, joined and trimmed");
        assert_ne!(sent[0]["with_timestamps"], json!(true));
        let line = wait_logged(c, log, "speech: Say: 50 characters = 3000 ms of Wav").await;
        assert!(line.contains("at 24000 Hz"), "{line}");

        // ---- MP3 as production sends it (MPEG-2 Layer III, 24 kHz mono, 64 kbit/s): a
        // real clip, decoded on the way
        let clip = real_mp3();
        let (clip_rate, speech) = decoded(&clip);
        assert_eq!(clip_rate, 24_000);
        assert!(speech.len() > 2 * 24_000, "{} samples", speech.len());
        lab.fake.script_tts_clip(clip.clone(), "audio/mpeg");
        let log = log_mark();
        let t0 = Instant::now();
        assert_eq!(lab.ok("say hello there").await, "");
        let took = t0.elapsed();
        devices_released(c).await;
        assert_eq!(streams(c), before + 2);
        let (rate, _, played) = last_stream(c);
        assert_eq!(rate, 24_000);
        played_exactly(&speech, &played, rate);
        assert!(
            took.as_millis() as usize >= speech.len() * 1000 / 24_000 - 100,
            "{took:?} for {} samples",
            speech.len()
        );
        let line = wait_logged(c, log, "speech: Say: 11 characters").await;
        assert!(
            line.contains("of Mp3") && line.contains(&format!("({} B at 24000 Hz)", clip.len())),
            "{line}"
        );
        assert_eq!(lab.fake.tts_requests()[1]["text"], "hello there");

        // ---- the emulator's own MP3: silent frames of the right length
        lab.fake
            .update_config(json!({"tts_format": "mp3"}))
            .expect("config");
        let t0 = Instant::now();
        assert_eq!(lab.ok(&format!("say {FOX}")).await, "");
        assert!(t0.elapsed() >= Duration::from_millis(2900));
        devices_released(c).await;
        let (rate, _, played) = last_stream(c);
        assert_eq!(rate, 24_000);
        // 125 frames of 24 ms; the decoder holds the first one back
        assert!(
            (71_000..=73_500).contains(&played.len()),
            "{} samples for 3 s",
            played.len()
        );
        assert!(played.iter().all(|&s| s == 0), "silence");

        // ---- the speaker is the shell's again
        lab.ok("tone 880 200").await;
        let (rate, _, tone) = last_stream(c);
        assert_eq!(rate, 16_000);
        assert!((3000..=3400).contains(&tone.len()), "{}", tone.len());
        never_both_open(&c.world.audio_log.borrow());
        let opens = c
            .world
            .audio_log
            .borrow()
            .iter()
            .filter(|e| **e == AudioEvent::SpeakerOpen(24_000))
            .count();
        assert_eq!(opens, 3, "one playback per `say`");
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn say_plays_the_clip_and_returns_when_it_has_been_played() {
    say_plays_the_clip(stationsim::boards::CORE2_V13);
}

#[test]
fn say_plays_the_clip_on_the_paper_board() {
    say_plays_the_clip(stationsim::boards::EPAPER_1IN54_V2);
}

/// A board whose speaker driver does 16 kHz only: the clip is resampled on its way.
#[test]
fn say_on_a_16_khz_speaker_is_resampled() {
    let mut caps = stationsim::boards::CORE2_V13;
    caps.audio.speaker_rates = &[16_000];
    let lab = lab_with(caps, json!({"tts_format": "wav"}));
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        assert_eq!(lab.ok(&format!("say {FOX}")).await, "");
        devices_released(c).await;
        let (rate, _, played) = last_stream(c);
        assert_eq!(rate, 16_000, "what the board has");
        let want = resample(&beeps(24_000, 3000), 24_000, 16_000);
        assert!(
            played.len() >= want.len() && played.len() <= want.len() + 16_000 * 3 / 10,
            "{} samples played of {}",
            played.len(),
            want.len()
        );
        let (similarity, _) = correlation(&want[..16_000], &played, 16_000 * 3 / 10);
        assert!(similarity > 0.95, "the first second: {similarity}");
        let (similarity, _) = correlation(&want[32_000..], &played, 16_000 * 3 / 10);
        assert!(similarity > 0.95, "the last second: {similarity}");

        // MP3 at 24 kHz through the same resampler
        let clip = real_mp3();
        let speech = resample(&decoded(&clip).1, 24_000, 16_000);
        lab.fake.script_tts_clip(clip, "audio/mpeg");
        assert_eq!(lab.ok("say hello").await, "");
        devices_released(c).await;
        let (rate, _, played) = last_stream(c);
        assert_eq!(rate, 16_000);
        let (similarity, _) = correlation(&speech[4000..36_000], &played, 16_000 * 3 / 10);
        assert!(similarity > 0.95, "the speech: {similarity}");
    })
    .unwrap();
    lab.no_violations();
}

/// A board without a speaker: the command says so, as every command for missing hardware.
#[test]
fn say_on_a_board_without_a_speaker_is_not_available() {
    let mut caps = stationsim::boards::CORE2_V13;
    caps.audio.speaker = false;
    let lab = lab_with(caps, json!({"tts_format": "wav"}));
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        refused(&lab, "say hello", "say: not available on this device\n").await;
        assert!(lab.fake.tts_requests().is_empty());
        assert_eq!(streams(c), 0);
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 2: who has the audio devices

#[test]
fn say_is_refused_during_a_call_a_dictation_and_while_something_else_plays() {
    let lab = lab_with(stationsim::boards::CORE2_V13, json!({"tts_format": "wav"}));
    lab.go(async |c| {
        to_chat(&lab, c).await;

        // ---- a call: refused with a plain word, nothing asked of the service, the call
        // goes on
        let log = log_mark();
        press(c, T.chat_call).await;
        wait_logged(c, log, "chat: call began").await;
        assert!(c.wait_until(10_000, || c.world.mic.borrow().active).await);
        assert!(c.wait_text(T.call_listening, 5000).await);
        let (opens, before) = (c.world.mic.borrow().opens, streams(c));
        refused(&lab, "say hello", "say: the station is in a call\n").await;
        assert!(lab.fake.tts_requests().is_empty());
        {
            let mic = c.world.mic.borrow();
            assert!(mic.active && mic.opens == opens, "the call's capture goes on");
        }
        assert_eq!(streams(c), before, "nothing was played");
        assert_eq!(lab.ok("echo in a call").await, "in a call\n");
        assert!(c.sees(T.call_listening), "still the call's screen");
        press(c, T.call_hangup).await;
        wait_logged(c, log, "chat: call ended").await;
        wait_logged(c, log, "ui: route Chat").await;
        devices_released(c).await;
        let call = lab.fake.calls().pop().expect("a call");
        assert_eq!(
            (call.close_code, call.closed_by.as_deref()),
            (Some(1000), Some("client")),
            "the call ended when the user hung up"
        );

        // ---- a dictation
        let opens = c.world.mic.borrow().opens;
        press(c, T.chat_dictate).await;
        assert!(
            c.wait_until(10_000, || {
                let mic = c.world.mic.borrow();
                mic.active && mic.opens > opens
            })
            .await,
            "the dictation records"
        );
        refused(&lab, "say hello", "say: the station is taking a dictation\n").await;
        assert!(c.world.mic.borrow().active, "the dictation goes on");
        assert!(lab.fake.tts_requests().is_empty());
        press(c, T.cancel).await;
        devices_released(c).await;
        assert!(c.wait_text(T.chat_dictate, 5000).await);

        // ---- the shell's own tone (a job in the background): the speaker is busy
        let before = streams(c);
        let r = lab
            .sh("tone 440 2500 & sleep 1; say hello; code=$?; wait; exit $code")
            .await;
        assert_eq!(r.exit_code, Some(1), "{r:?}");
        assert!(r.stderr.contains("say: the speaker is busy\n"), "{r:?}");
        assert!(lab.fake.tts_requests().is_empty());
        assert_eq!(streams(c), before + 1, "the tone, and nothing else");
        let (rate, _, tone) = last_stream(c);
        assert_eq!(rate, 16_000);
        assert!((39_000..=41_000).contains(&tone.len()), "{}", tone.len());

        // ---- and the other way round: while the station speaks the shell's `tone` and
        // `rec` are refused, and the speech goes on
        let r = lab
            .sh(&format!(
                "(say {FOX}; echo say=$? > /tmp/said) & sleep 1; tone 440 100; echo tone=$?; rec /tmp/during.wav 1; echo rec=$?; wait; cat /tmp/said"
            ))
            .await;
        assert_eq!(r.stdout, "tone=1\nrec=1\nsay=0\n", "{r:?}");
        assert!(r.stderr.contains("tone: audio is busy\n"), "{r:?}");
        devices_released(c).await;
        assert_eq!(streams(c), before + 2);
        let (rate, _, played) = last_stream(c);
        played_exactly(&beeps(24_000, 3000), &played, rate);
        never_both_open(&c.world.audio_log.borrow());
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 3: stopping

#[test]
fn a_cancelled_say_stops_at_once_and_a_call_or_a_dictation_stops_it_too() {
    let lab = lab_with(stationsim::boards::CORE2_V13, json!({"tts_format": "wav"}));
    lab.go(async |c| {
        to_chat(&lab, c).await;
        let machine = lab.machine().await;
        // 12 s of speech
        let long = format!("say {}", words(200));
        let speaks = async |c: &Ctl<'_>| {
            let id = start(&lab, &long).await;
            assert!(
                c.wait_until(10_000, || playing(c).is_some_and(|n| n >= 24_000))
                    .await,
                "the station speaks"
            );
            id
        };

        // ---- the bot cancels the request
        let id = speaks(c).await;
        let at = playing(c).unwrap();
        let t0 = Instant::now();
        lab.fake
            .enqueue(&machine, EnqueueSpec::cancel(&id))
            .expect("enqueue");
        assert!(
            c.wait_until(5000, || !c.world.speaker.borrow().active)
                .await,
            "the speaker stops"
        );
        let (silent_in, more) = (t0.elapsed(), last_stream(c).2.len() - at);
        println!("cancel: the speaker was closed {silent_in:?} after the cancel was queued at the backend, {more} samples later");
        assert!(
            silent_in < Duration::from_millis(1000) && more < 24_000 / 2,
            "{silent_in:?}, {more} samples"
        );
        let r = lab.done(&id).await;
        assert!(r.cancel_requested, "{r:?}");
        assert_eq!(
            r.exit.as_ref().map(|e| &e["aborted"]),
            Some(&json!(true)),
            "{r:?}"
        );
        // the devices are free at once, and nothing of the speech comes later
        let before = streams(c);
        lab.ok("tone 880 200").await;
        let (rate, _, tone) = last_stream(c);
        assert_eq!((rate, streams(c)), (16_000, before + 1));
        assert!((3000..=3400).contains(&tone.len()), "{}", tone.len());
        c.sleep(500).await;
        assert_eq!(streams(c), before + 1);
        devices_released(c).await;

        // ---- the command's time-out ends it
        let id = start_with(&lab, &long, 2000).await;
        assert!(c.wait_until(10_000, || playing(c).is_some()).await);
        let r = finished(&lab, &id, 30).await;
        assert_eq!(
            r.exit.as_ref().map(|e| &e["abortReason"]),
            Some(&json!("SHELL_ABORT_REASON_TIMEOUT")),
            "{r:?}"
        );
        assert!(
            c.wait_until(500, || !c.world.speaker.borrow().active).await,
            "the speaker stops with the command"
        );
        let cut = last_stream(c).2.len();
        assert!(cut < 24_000 * 5 / 2, "{cut} samples were played in 2 s");
        lab.ok("tone 880 200").await;
        devices_released(c).await;

        // ---- a call begins while the station speaks: the call comes first
        let id = speaks(c).await;
        let log = log_mark();
        press(c, T.chat_call).await;
        wait_logged(c, log, "chat: call began").await;
        let r = finished(&lab, &id, 30).await;
        assert_eq!(
            (r.exit_code, r.stderr.as_str()),
            (Some(1), "say: stopped: a call began\n"),
            "{r:?}"
        );
        assert!(
            c.wait_until(10_000, || c.world.mic.borrow().active).await,
            "the call has the microphone"
        );
        assert!(!c.world.speaker.borrow().active);
        assert!(c.wait_text(T.call_listening, 5000).await);
        press(c, T.call_hangup).await;
        wait_logged(c, log, "chat: call ended").await;
        wait_logged(c, log, "ui: route Chat").await;
        devices_released(c).await;

        // ---- a dictation begins while the station speaks: the same
        let id = speaks(c).await;
        let opens = c.world.mic.borrow().opens;
        press(c, T.chat_dictate).await;
        assert!(
            c.wait_until(10_000, || {
                let mic = c.world.mic.borrow();
                mic.active && mic.opens > opens
            })
            .await,
            "the dictation records"
        );
        let r = finished(&lab, &id, 30).await;
        assert_eq!(
            (r.exit_code, r.stderr.as_str()),
            (Some(1), "say: stopped: a dictation began\n"),
            "{r:?}"
        );
        press(c, T.cancel).await;
        devices_released(c).await;

        // ---- after all that the station speaks as before
        lab.ok("say hello").await;
        assert_eq!(lab.fake.tts_requests().len(), 5);
        never_both_open(&c.world.audio_log.borrow());
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 4: one after the other, and what goes wrong

#[test]
fn two_says_take_turns_and_failures_are_plain_words() {
    let lab = lab_with(stationsim::boards::CORE2_V13, json!({"tts_format": "wav"}));
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;

        // ---- two in one command line: the second begins when the first has been played
        let before = c.world.audio_log.borrow().len();
        let t0 = Instant::now();
        // 23 and 25 characters: 1.38 s and 1.5 s
        let out = lab
            .ok("say one two three four five; say six seven eight nine ten.; echo done")
            .await;
        let took = t0.elapsed();
        assert_eq!(out, "done\n");
        assert!(took >= Duration::from_millis(2600), "{took:?}");
        let texts: Vec<Value> = lab
            .fake
            .tts_requests()
            .iter()
            .map(|r| r["text"].clone())
            .collect();
        assert_eq!(
            texts,
            ["one two three four five", "six seven eight nine ten."]
        );
        devices_released(c).await;
        assert_eq!(
            speaker_events(&c.world.audio_log.borrow()[before..]),
            [
                AudioEvent::SpeakerOpen(24_000),
                AudioEvent::SpeakerClose,
                AudioEvent::SpeakerOpen(24_000),
                AudioEvent::SpeakerClose
            ]
        );
        {
            let speaker = c.world.speaker.borrow();
            let n = speaker.played.len();
            played_exactly(&beeps(24_000, 1380), &speaker.played[n - 2].2, 24_000);
            played_exactly(&beeps(24_000, 1500), &speaker.played[n - 1].2, 24_000);
        }

        // ---- two at once (one of them in the background): the second waits its turn
        let before = c.world.audio_log.borrow().len();
        let out = lab
            .ok("say first of two at once & say second of the two; wait; echo both")
            .await;
        assert!(out.ends_with("both\n"), "{out:?}");
        devices_released(c).await;
        assert_eq!(
            speaker_events(&c.world.audio_log.borrow()[before..]),
            [
                AudioEvent::SpeakerOpen(24_000),
                AudioEvent::SpeakerClose,
                AudioEvent::SpeakerOpen(24_000),
                AudioEvent::SpeakerClose
            ]
        );
        assert_eq!(lab.fake.tts_requests().len(), 4);

        // ---- nothing to say, and too much
        for command in ["say", "say ''", "say '  '"] {
            let r = lab.sh(command).await;
            assert_eq!(r.exit_code, Some(2), "{command}: {r:?}");
            assert!(r.stderr.contains("usage: say TEXT"), "{r:?}");
        }
        let r = lab.sh(&format!("say {}", words(1501))).await;
        assert_eq!(
            (r.exit_code, r.stderr.as_str()),
            (
                Some(1),
                "say: the text is too long (1501 characters; the limit is 1500)\n"
            ),
            "{r:?}"
        );
        assert_eq!(lab.fake.tts_requests().len(), 4, "neither was sent");

        // ---- the account's plan has no speech synthesis
        lab.fake
            .update_config(json!({"tts_denied": true}))
            .expect("config");
        let before = streams(c);
        refused(
            &lab,
            "say hello",
            "say: speech synthesis is not available for this account\n",
        )
        .await;
        // ... and a command line goes on after it
        let r = lab.sh("say hello || echo not said").await;
        assert_eq!((r.exit_code, r.stdout.as_str()), (Some(0), "not said\n"));
        assert_eq!(streams(c), before, "the speaker was not opened");
        devices_released(c).await;

        // ---- the service answers with something that is no audio
        lab.fake
            .update_config(json!({"tts_denied": false}))
            .expect("config");
        lab.fake
            .script_tts_clip(b"<html>not audio</html>".repeat(200), "text/html");
        refused(
            &lab,
            "say hello",
            "say: the speech service sent audio this firmware cannot play\n",
        )
        .await;
        assert_eq!(streams(c), before);

        // ---- the backend cannot be reached when the command runs (a background job that
        // speaks a little later)
        lab.ok("(sleep 2; say hello 2> /tmp/say.err; echo $? > /tmp/say.code) > /dev/null 2>&1 &")
            .await;
        lab.offline.set(true);
        c.sleep(6000).await;
        lab.offline.set(false);
        let mut answer = String::new();
        for _ in 0..40 {
            let r = lab.sh("cat /tmp/say.code /tmp/say.err").await;
            if r.exit_code == Some(0) {
                answer = r.stdout;
                break;
            }
            c.sleep(500).await;
        }
        assert_eq!(answer, "1\nsay: the speech service cannot be reached\n");
        assert_eq!(streams(c), before);

        // ---- and then it speaks again
        lab.ok("say hello").await;
        assert_eq!(streams(c), before + 1);
        never_both_open(&c.world.audio_log.borrow());
    })
    .unwrap();
    // (the scripted "clip" and the outage are this test's own doing)
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 5: the reply to a spoken message

#[test]
fn the_reply_to_a_spoken_message_is_spoken() {
    const REPLY: &str = "It is **sunny**, five degrees. Take a scarf!";
    const SPOKEN: &str = "It is sunny, five degrees. Take a scarf!";
    const { assert!(station::config::SPEAK_REPLIES) };
    let mut lab = lab_with(
        stationsim::boards::CORE2_V13,
        json!({"tts_format": "wav", "reply_delay_ms": 300}),
    );
    // (the replies end 3 s after the last one, not 30)
    lab.cloud().reply_quiet = embassy_time::Duration::from_secs(3);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        assert!(
            c.wait_until(20_000, || main_bot(c).is_some()).await,
            "the bots are known"
        );
        let bot = main_bot(c).unwrap();
        let before = streams(c);

        // ---- "Hey Grok, what is the weather like?" — the message goes out, the chat is on
        // the glass, and when the bot has answered the station reads the answer out
        lab.fake.script_reply(
            MAIN,
            ReplyScript {
                text: Some(REPLY.into()),
                ..Default::default()
            },
        );
        let log = log_mark();
        c.send_voice(bot, "What is the weather like?");
        wait_logged(c, log, "ui: route Chat").await;
        assert!(c.wait_text("What is the weather like?", 10_000).await);
        let line = wait_logged(c, log, "speech: the reply of bot").await;
        assert!(
            line.contains(&format!("({} bytes)", SPOKEN.len())),
            "{line}"
        );
        assert!(
            c.wait_until(10_000, || streams(c) == before + 1).await,
            "the station speaks"
        );
        wait_logged(c, log, "speech: Reply: 40 characters").await;
        devices_released(c).await;
        let sent = lab.fake.sent_messages();
        assert_eq!(sent.len(), 1, "{sent:?}");
        let asked = lab.fake.tts_requests();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(asked[0]["text"], SPOKEN, "the answer as plain text");
        let (rate, _, played) = last_stream(c);
        // 40 characters: 2.4 s
        played_exactly(&beeps(24_000, 2400), &played, rate);

        // ---- a message the bot writes by itself once the replies have ended is shown, not
        // spoken
        wait_logged(
            c,
            log,
            &format!("speech: the replies of bot {bot} end (the bot is silent)"),
        )
        .await;
        lab.on(|f| {
            f.say(
                MAIN,
                "",
                ReplyScript {
                    text: Some("By the way: rain tomorrow.".into()),
                    ..Default::default()
                },
            )
        })
        .expect("the bot exists");
        assert!(c.wait_text("By the way: rain tomorrow.", 10_000).await);
        c.sleep(1500).await;
        assert_eq!((streams(c), lab.fake.tts_requests().len()), (before + 1, 1));

        // ---- a reply that is due while a `say` plays waits for its turn
        lab.fake.script_reply(
            MAIN,
            ReplyScript {
                text: Some("Still sunny.".into()),
                ..Default::default()
            },
        );
        // (6 s of it)
        let long = words(100);
        let speaking = start(&lab, &format!("say {long}")).await;
        assert!(c.wait_until(10_000, || playing(c).is_some()).await);
        let log = log_mark();
        c.send_voice(bot, "And now?");
        wait_logged(c, log, "speech: the reply of bot").await;
        assert!(playing(c).is_some(), "the `say` is still being played");
        assert_eq!(finished(&lab, &speaking, 30).await.exit_code, Some(0));
        wait_logged(c, log, "speech: Reply: 12 characters").await;
        devices_released(c).await;
        let texts: Vec<Value> = lab
            .fake
            .tts_requests()
            .iter()
            .map(|r| r["text"].clone())
            .collect();
        assert_eq!(texts, [SPOKEN, long.as_str(), "Still sunny."]);
        assert_eq!(streams(c), before + 3);
        never_both_open(&c.world.audio_log.borrow());
    })
    .unwrap();
    lab.no_violations();
}

/// A reply that is due during a dictation is not spoken (and not kept for later).
#[test]
fn a_reply_is_not_spoken_into_a_dictation() {
    let lab = lab_with(
        stationsim::boards::CORE2_V13,
        json!({"tts_format": "wav", "reply_delay_ms": 2500}),
    );
    lab.go(async |c| {
        to_chat(&lab, c).await;
        let bot = main_bot(c).unwrap();
        let before = streams(c);
        lab.fake.script_reply(
            MAIN,
            ReplyScript {
                text: Some("A late answer.".into()),
                ..Default::default()
            },
        );
        let log = log_mark();
        c.send_voice(bot, "A question");
        assert!(c.wait_text("A question", 10_000).await);
        // the user dictates the next message while the bot is still thinking
        let opens = c.world.mic.borrow().opens;
        press(c, T.chat_dictate).await;
        assert!(
            c.wait_until(10_000, || {
                let mic = c.world.mic.borrow();
                mic.active && mic.opens > opens
            })
            .await,
            "the dictation records"
        );
        assert!(
            c.wait_text("A late answer.", 15_000).await,
            "the answer is shown"
        );
        let line = wait_logged(c, log, "speech: the reply of bot").await;
        assert!(line.contains("is not spoken"), "{line}");
        assert!(c.world.mic.borrow().active, "the dictation goes on");
        press(c, T.cancel).await;
        devices_released(c).await;
        c.sleep(1000).await;
        assert_eq!(streams(c), before, "nothing was played, then or later");
        assert!(lab.fake.tts_requests().is_empty());
    })
    .unwrap();
    lab.no_violations();
}

/// The bot answers in several messages ("let me look", then the answer): each one is spoken
/// as it comes, in order, until the bot has been silent for `reply_quiet` after the last one
/// was spoken; while more may come the chat shows the bot at work. A touch while one is
/// spoken stops it and ends the replies; the next spoken message starts anew.
#[test]
fn the_replies_to_a_spoken_message_are_spoken_until_the_bot_falls_silent() {
    const FIRST: &str = "One moment, I will look it up.";
    const SECOND: &str = "It is **sunny** today.";
    let mut lab = lab_with(
        stationsim::boards::CORE2_V13,
        json!({"tts_format": "wav", "reply_delay_ms": 300}),
    );
    // (30 s in the product: the third message comes 40 s after the second)
    lab.cloud().reply_quiet = embassy_time::Duration::from_secs(6);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        assert!(
            c.wait_until(20_000, || main_bot(c).is_some()).await,
            "the bots are known"
        );
        let bot = main_bot(c).unwrap();
        let before = streams(c);
        let texts = || -> Vec<String> {
            lab.fake
                .tts_requests()
                .iter()
                .map(|r| r["text"].as_str().unwrap_or_default().to_owned())
                .collect()
        };
        // what the chat's status line shows
        let activity = || {
            c.models().iter().rev().find_map(|m| match m {
                Model::Chat(uimodel::ChatUpdate::Activity(a)) => Some(a.clone()),
                _ => None,
            })
        };
        let bot_says = |text: &str| {
            let script = ReplyScript {
                text: Some(text.into()),
                ..Default::default()
            };
            lab.on(|f| f.say(MAIN, "", script)).expect("the bot exists");
        };

        // ---- two messages 5 s apart: both spoken, in order
        lab.fake.script_reply(
            MAIN,
            ReplyScript {
                text: Some(FIRST.into()),
                ..Default::default()
            },
        );
        let log = log_mark();
        c.send_voice(bot, "What is the weather like?");
        wait_logged(c, log, "speech: the reply of bot").await;
        let first_came = Instant::now();
        wait_logged(c, log, "speech: Reply: 30 characters").await;
        // the bot is idle, but more may come: the chat shows it at work
        assert_eq!(activity(), Some(uimodel::BotActivity::Thinking));
        c.sleep(5000u64.saturating_sub(first_came.elapsed().as_millis() as u64))
            .await;
        let log = log_mark();
        bot_says(SECOND);
        wait_logged(c, log, "speech: Reply: 18 characters").await;
        assert_eq!(texts(), [FIRST, "It is sunny today."]);
        assert_eq!(streams(c), before + 2);

        // ---- the bot falls silent: the replies end, the chat shows it idle; what it writes
        // later is shown, not spoken
        wait_logged(
            c,
            log,
            &format!("speech: the replies of bot {bot} end (the bot is silent)"),
        )
        .await;
        assert!(
            c.wait_until(5000, || activity() == Some(uimodel::BotActivity::Idle))
                .await,
            "the status line goes"
        );
        let log = log_mark();
        bot_says("By the way: rain tomorrow.");
        assert!(c.wait_text("By the way: rain tomorrow.", 10_000).await);
        c.sleep(1500).await;
        assert_eq!((streams(c), texts().len()), (before + 2, 2));
        let handed: Vec<_> = log_lines()[log..]
            .iter()
            .filter(|l| l.contains("speech: the reply of bot"))
            .cloned()
            .collect();
        assert!(handed.is_empty(), "{handed:?}");

        // ---- a touch while a reply is spoken stops it, and nothing more is spoken
        lab.fake.script_reply(
            MAIN,
            ReplyScript {
                // (6 s of it)
                text: Some(words(100)),
                ..Default::default()
            },
        );
        let log = log_mark();
        c.send_voice(bot, "Tell me everything.");
        assert!(c.wait_until(15_000, || playing(c).is_some()).await);
        c.sleep(1000).await;
        c.tap(160, 120).await;
        wait_logged(
            c,
            log,
            &format!("speech: the replies of bot {bot} end (stopped by the user)"),
        )
        .await;
        devices_released(c).await;
        let (rate, _, played) = last_stream(c);
        assert!(
            played.len() < rate as usize * 4,
            "stopped: {} samples played",
            played.len()
        );
        bot_says("And one more thing.");
        assert!(c.wait_text("And one more thing.", 10_000).await);
        c.sleep(1500).await;
        assert_eq!((streams(c), texts().len()), (before + 3, 3));

        // ---- the next spoken message starts anew
        lab.fake.script_reply(
            MAIN,
            ReplyScript {
                text: Some("Here again.".into()),
                ..Default::default()
            },
        );
        let log = log_mark();
        c.send_voice(bot, "Are you there?");
        wait_logged(c, log, "speech: Reply: 11 characters").await;
        assert_eq!(streams(c), before + 4);
        assert_eq!(texts().last().map(String::as_str), Some("Here again."));
        devices_released(c).await;
        never_both_open(&c.world.audio_log.borrow());
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 6: bounded memory

/// A minute of speech through a spool of 64 kB: the clip (2.9 MB of PCM here; 480 kB as MP3)
/// is read from the socket at the pace of the playback and played whole.
#[test]
fn a_minute_of_speech_with_a_small_spool_is_played_whole() {
    let mut lab = lab_with(stationsim::boards::CORE2_V13, json!({"tts_format": "wav"}));
    lab.cloud().speech_spool_bytes = 64 * 1024;
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        let text = words(1000);
        let log = log_mark();
        let t0 = Instant::now();
        // (the bot's requests come with 30 s after which the command becomes a background
        // job; here it gets the time it needs)
        let id = start_with(&lab, &format!("say {text}"), 120_000).await;
        assert!(
            c.wait_until(10_000, || playing(c).is_some_and(|n| n >= 24_000))
                .await
        );
        let r = finished(&lab, &id, 120).await;
        let took = t0.elapsed();
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        assert!(
            took >= Duration::from_secs(60) && took < Duration::from_secs(66),
            "{took:?}"
        );
        devices_released(c).await;
        let (rate, _, played) = last_stream(c);
        played_exactly(&beeps(24_000, 60_000), &played, rate);
        // what the request held: the spool at its cap, a second of playout, a frame, the heads
        let line = wait_logged(c, log, "speech: Say: 1000 characters = 60000 ms of Wav").await;
        let buffers = 64 * 1024 + 48_000 + 2304 + 1024 + 2048;
        assert!(
            line.ends_with(&format!("; {buffers} B of buffers")),
            "{line}"
        );

        // the same as MP3: 12 s, 96 kB through the 64 kB
        lab.fake
            .update_config(json!({"tts_format": "mp3"}))
            .expect("config");
        let t0 = Instant::now();
        let id = start(&lab, &format!("say {}", words(200))).await;
        let r = finished(&lab, &id, 60).await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        assert!(t0.elapsed() >= Duration::from_millis(11_900));
        devices_released(c).await;
        let (_, _, played) = last_stream(c);
        assert!(
            (287_000..=289_500).contains(&played.len()),
            "{} samples for 12 s",
            played.len()
        );
    })
    .unwrap();
    lab.no_violations();
}
